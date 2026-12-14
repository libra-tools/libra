//! Shared sparse-checkout rules engine (`.libra/info/sparse-checkout`, cone &
//! non-cone matching, config helpers; `CSR2-01` / `#551` & `CFP-17` / `#756`).

use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::{
    internal::config::{
        LocalIdentityTarget, current_cli_config_override_last, parse_git_config_bool,
        read_cascaded_config_value_strict,
    },
    utils::{atomic_write::write_atomic, util},
};

/// Maximum size accepted when reading `.libra/info/sparse-checkout` or
/// `--rules-file` inputs (16 MiB).
pub const MAX_SPARSE_CHECKOUT_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub const CONFIG_SPARSE_CHECKOUT: &str = "core.sparseCheckout";
pub const CONFIG_SPARSE_CHECKOUT_CONE: &str = "core.sparseCheckoutCone";
pub const CONFIG_INDEX_SPARSE: &str = "index.sparse";
pub const CONFIG_ADVICE_UPDATE_SPARSE_PATH: &str = "advice.updateSparsePath";

#[derive(Debug, thiserror::Error)]
pub enum SparseCheckoutError {
    #[error("failed to access sparse-checkout file '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("refusing to follow symlink at sparse-checkout path '{path}'")]
    SymlinkRefused { path: PathBuf },
    #[error("sparse-checkout path '{path}' is not a regular file")]
    NotRegularFile { path: PathBuf },
    #[error("sparse-checkout path '{path}' is not a directory")]
    NotDirectory { path: PathBuf },
    #[error("sparse-checkout file '{path}' is {size} bytes, exceeding {limit}-byte limit")]
    FileTooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    #[error("sparse-checkout file '{path}' contains invalid UTF-8")]
    InvalidUtf8 { path: PathBuf },
    #[error("invalid cone-mode pattern '{pattern}': {reason}")]
    InvalidConePattern { pattern: String, reason: String },
    #[error("failed to read sparse-checkout configuration '{key}': {detail}")]
    ConfigRead { key: String, detail: String },
    #[error("bad boolean config value '{value}' for '{key}'")]
    ConfigInvalidBool { key: String, value: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparseCheckoutMode {
    Cone,
    NonCone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparseCheckoutConfig {
    pub enabled: bool,
    pub cone: bool,
    pub sparse_index: bool,
}

#[derive(Debug, Clone)]
struct NonConePattern {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    glob: String,
}

/// Compiled sparse-checkout rules supporting both Git cone mode and non-cone
/// gitignore-style pattern mode.
#[derive(Debug, Clone)]
pub struct SparseCheckoutRules {
    mode: SparseCheckoutMode,
    cone_recursive_dirs: HashSet<String>,
    cone_parent_dirs: HashSet<String>,
    cone_list_dirs: Vec<String>,
    non_cone_patterns: Vec<NonConePattern>,
    raw_lines: Vec<String>,
    cone_fallback_warning: bool,
}

impl SparseCheckoutRules {
    /// Cone-mode rules matching only top-level root files (`/*` and `!/*/`).
    pub fn cone_root_only() -> Self {
        let mut parent_dirs = HashSet::new();
        parent_dirs.insert(String::new());
        Self {
            mode: SparseCheckoutMode::Cone,
            cone_recursive_dirs: HashSet::new(),
            cone_parent_dirs: parent_dirs,
            cone_list_dirs: Vec::new(),
            non_cone_patterns: Vec::new(),
            raw_lines: vec!["/*".to_string(), "!/*/".to_string()],
            cone_fallback_warning: false,
        }
    }

    /// Construct cone-mode rules from directory arguments (e.g. `["src/lib", "docs"]`).
    pub fn from_cone_dirs(dirs: &[String], skip_checks: bool) -> Result<Self, SparseCheckoutError> {
        let mut normalized = BTreeSet::new();
        for raw in dirs {
            if let Some(dir) = normalize_cone_dir(raw, skip_checks)? {
                normalized.insert(dir);
            }
        }
        // Collapse directories subsumed by an already-selected ancestor.
        let mut minimal: Vec<String> = Vec::new();
        for dir in normalized {
            let subsumed = minimal.iter().any(|existing| {
                dir.starts_with(existing.as_str())
                    && dir.as_bytes().get(existing.len()) == Some(&b'/')
            });
            if !subsumed {
                minimal.push(dir);
            }
        }
        Ok(Self::from_normalized_cone_dirs(minimal))
    }

    fn from_normalized_cone_dirs(dirs: Vec<String>) -> Self {
        let mut recursive_dirs = HashSet::with_capacity(dirs.len());
        let mut parent_dirs = HashSet::new();
        parent_dirs.insert(String::new());
        for dir in &dirs {
            recursive_dirs.insert(dir.clone());
            let mut prefix = String::new();
            let parts: Vec<&str> = dir.split('/').collect();
            for part in parts.iter().take(parts.len().saturating_sub(1)) {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                parent_dirs.insert(prefix.clone());
            }
        }
        let mut rules = Self {
            mode: SparseCheckoutMode::Cone,
            cone_recursive_dirs: recursive_dirs,
            cone_parent_dirs: parent_dirs,
            cone_list_dirs: dirs,
            non_cone_patterns: Vec::new(),
            raw_lines: Vec::new(),
            cone_fallback_warning: false,
        };
        rules.raw_lines = rules
            .to_file_contents()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        rules
    }

    /// Construct non-cone rules from raw gitignore-style pattern lines.
    pub fn from_non_cone_patterns(patterns: &[String]) -> Self {
        let mut compiled = Vec::new();
        let mut raw_lines = Vec::new();
        for raw in patterns {
            let line = raw.trim_end_matches('\r');
            raw_lines.push(line.to_string());
            if let Some(pat) = compile_non_cone_pattern(line) {
                compiled.push(pat);
            }
        }
        Self {
            mode: SparseCheckoutMode::NonCone,
            cone_recursive_dirs: HashSet::new(),
            cone_parent_dirs: HashSet::new(),
            cone_list_dirs: Vec::new(),
            non_cone_patterns: compiled,
            raw_lines,
            cone_fallback_warning: false,
        }
    }

    /// Parse raw `.libra/info/sparse-checkout` bytes under the requested mode.
    ///
    /// When `cone_requested` is `true` and the file conforms to Git's cone
    /// pattern grammar (`/*`, `!/*/`, `/dir/`, `!/dir/*/`), returns a `Cone`
    /// rule set. If non-cone patterns are encountered, falls back cleanly to
    /// `NonCone` mode with `cone_fallback_warning() == true` (matching Git).
    pub fn parse_bytes(
        bytes: &[u8],
        path_for_error: &Path,
        cone_requested: bool,
    ) -> Result<Self, SparseCheckoutError> {
        let text = std::str::from_utf8(bytes).map_err(|_| SparseCheckoutError::InvalidUtf8 {
            path: path_for_error.to_path_buf(),
        })?;
        Ok(Self::parse_str(text, cone_requested))
    }

    /// Parse sparse-checkout rule text under the requested mode.
    pub fn parse_str(text: &str, cone_requested: bool) -> Self {
        let lines: Vec<String> = text
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect();
        if cone_requested {
            if let Some(cone_dirs) = try_parse_cone_lines(&lines) {
                return Self::from_normalized_cone_dirs(cone_dirs);
            }
            let mut fallback = Self::from_non_cone_patterns(&lines);
            fallback.cone_fallback_warning = true;
            return fallback;
        }
        Self::from_non_cone_patterns(&lines)
    }

    pub fn mode(&self) -> SparseCheckoutMode {
        self.mode
    }

    pub fn cone_fallback_warning(&self) -> bool {
        self.cone_fallback_warning
    }

    pub fn cone_dirs(&self) -> &[String] {
        &self.cone_list_dirs
    }

    /// Return display entries for `libra sparse-checkout list`.
    pub fn list_entries(&self) -> Vec<String> {
        match self.mode {
            SparseCheckoutMode::Cone => self.cone_list_dirs.clone(),
            SparseCheckoutMode::NonCone => self.raw_lines.clone(),
        }
    }

    /// Serialize rules to `.libra/info/sparse-checkout` format (matching Git).
    pub fn to_file_contents(&self) -> String {
        match self.mode {
            SparseCheckoutMode::Cone => {
                let mut out = String::from("/*\n!/*/\n");
                let mut parent_only: Vec<&String> = self
                    .cone_parent_dirs
                    .iter()
                    .filter(|d| !d.is_empty() && !self.cone_recursive_dirs.contains(*d))
                    .collect();
                parent_only.sort();
                let mut all_entries: Vec<(&str, bool)> = Vec::new();
                for dir in parent_only {
                    all_entries.push((dir.as_str(), false));
                }
                for dir in &self.cone_list_dirs {
                    all_entries.push((dir.as_str(), true));
                }
                all_entries.sort_by(|a, b| a.0.cmp(b.0));
                for (dir, recursive) in all_entries {
                    let escaped = escape_cone_path(dir);
                    out.push('/');
                    out.push_str(&escaped);
                    out.push_str("/\n");
                    if !recursive {
                        out.push_str("!/");
                        out.push_str(&escaped);
                        out.push_str("/*/\n");
                    }
                }
                out
            }
            SparseCheckoutMode::NonCone => {
                let mut out = String::new();
                for line in &self.raw_lines {
                    out.push_str(line);
                    out.push('\n');
                }
                out
            }
        }
    }

    /// Evaluate whether a repository-relative path belongs to the sparse view.
    ///
    /// Returns `true` when the path should be materialized in the working tree
    /// (`skip_worktree = false`) and `false` when it lies outside the sparse
    /// definition (`skip_worktree = true`).
    pub fn matches_path(&self, repo_rel_path: &str) -> bool {
        let normalized = normalize_repo_rel_path(repo_rel_path);
        if normalized.is_empty() {
            return true;
        }
        match self.mode {
            SparseCheckoutMode::Cone => self.matches_cone(&normalized),
            SparseCheckoutMode::NonCone => self.matches_non_cone(&normalized),
        }
    }

    fn matches_cone(&self, path: &str) -> bool {
        let Some((parent, _leaf)) = path.rsplit_once('/') else {
            // Top-level root files always match in cone mode (`/*` + `!/*/`).
            return true;
        };
        if self.cone_parent_dirs.contains(parent) || self.cone_recursive_dirs.contains(parent) {
            return true;
        }
        let mut cursor = parent;
        while let Some((anc, _)) = cursor.rsplit_once('/') {
            if self.cone_recursive_dirs.contains(anc) {
                return true;
            }
            cursor = anc;
        }
        false
    }

    fn matches_non_cone(&self, path: &str) -> bool {
        // Collect all ancestor directory prefixes of `path` (e.g. for `"a/b/c"`,
        // ancestors are `["a", "a/b"]`).
        let mut ancestors: Vec<&str> = Vec::new();
        for (idx, byte) in path.bytes().enumerate() {
            if byte == b'/' {
                ancestors.push(&path[..idx]);
            }
        }

        let mut matched = false;
        for pat in &self.non_cone_patterns {
            let hit = if pat.dir_only {
                ancestors
                    .iter()
                    .any(|anc| non_cone_pattern_matches_candidate(pat, anc))
            } else {
                non_cone_pattern_matches_candidate(pat, path)
                    || ancestors
                        .iter()
                        .any(|anc| non_cone_pattern_matches_candidate(pat, anc))
            };
            if hit {
                matched = !pat.negated;
            }
        }
        matched
    }
}

fn normalize_repo_rel_path(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    while let Some(stripped) = s.strip_prefix('/') {
        s = stripped.to_string();
    }
    while s.ends_with('/') {
        s.pop();
    }
    s
}

fn normalize_cone_dir(raw: &str, skip_checks: bool) -> Result<Option<String>, SparseCheckoutError> {
    let trimmed = raw.trim_end_matches('\r');
    if !skip_checks {
        if trimmed.starts_with('!') {
            return Err(SparseCheckoutError::InvalidConePattern {
                pattern: trimmed.to_string(),
                reason: "negated patterns are not allowed in cone mode".to_string(),
            });
        }
        if trimmed.contains(['*', '?', '[', ']', '\\']) {
            return Err(SparseCheckoutError::InvalidConePattern {
                pattern: trimmed.to_string(),
                reason: "wildcards and backslash escapes are not allowed in cone mode".to_string(),
            });
        }
    }
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced.trim_matches('/');
    if stripped.is_empty() || stripped == "." {
        return Ok(None);
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(SparseCheckoutError::InvalidConePattern {
                pattern: trimmed.to_string(),
                reason: "'..' path traversal is not allowed".to_string(),
            });
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

fn escape_cone_path(dir: &str) -> String {
    let mut out = String::with_capacity(dir.len());
    for ch in dir.chars() {
        if matches!(ch, '!' | '#' | '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn unescape_cone_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Try to parse lines strictly as a Git cone-mode sparse-checkout file.
/// Returns `Some(recursive_dirs)` if valid cone grammar, or `None` if any line
/// falls outside cone grammar.
fn try_parse_cone_lines(lines: &[String]) -> Option<Vec<String>> {
    let mut seen_root_star = false;
    let mut seen_root_exclude = false;
    let mut included_dirs: BTreeSet<String> = BTreeSet::new();
    let mut excluded_children_of: HashSet<String> = HashSet::new();

    let mut non_empty_count = 0usize;
    for raw in lines {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        non_empty_count += 1;
        if line == "/*" {
            seen_root_star = true;
            continue;
        }
        if line == "!/*/" {
            seen_root_exclude = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("!/")
            && let Some(dir_raw) = rest.strip_suffix("/*/")
        {
            if dir_raw.is_empty() || has_unescaped_glob(dir_raw) {
                return None;
            }
            excluded_children_of.insert(unescape_cone_path(dir_raw));
            continue;
        }
        if let Some(rest) = line.strip_prefix('/')
            && let Some(dir_raw) = rest.strip_suffix('/')
        {
            if dir_raw.is_empty() || has_unescaped_glob(dir_raw) {
                return None;
            }
            included_dirs.insert(unescape_cone_path(dir_raw));
            continue;
        }
        return None;
    }

    if non_empty_count == 0 {
        return Some(Vec::new());
    }
    if !seen_root_star || !seen_root_exclude {
        return None;
    }

    // Every directory in `included_dirs` that does NOT have a corresponding
    // `!/<dir>/*/` is a recursive cone directory.
    let mut recursive: Vec<String> = included_dirs
        .into_iter()
        .filter(|dir| !excluded_children_of.contains(dir))
        .collect();
    recursive.sort();
    // Collapse redundant descendants.
    let mut minimal: Vec<String> = Vec::new();
    for dir in recursive {
        let subsumed = minimal.iter().any(|existing| {
            dir.starts_with(existing.as_str()) && dir.as_bytes().get(existing.len()) == Some(&b'/')
        });
        if !subsumed {
            minimal.push(dir);
        }
    }
    Some(minimal)
}

fn has_unescaped_glob(s: &str) -> bool {
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if matches!(ch, '*' | '?' | '[' | ']') {
            return true;
        }
    }
    false
}

fn strip_trailing_unescaped_spaces(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0usize;
        let mut idx = end - 1;
        while idx > 0 && bytes[idx - 1] == b'\\' {
            backslashes += 1;
            idx -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &s[..end]
}

fn compile_non_cone_pattern(raw: &str) -> Option<NonConePattern> {
    let trimmed = strip_trailing_unescaped_spaces(raw);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') {
        return None;
    }
    let (negated, rest) = if let Some(after) = trimmed.strip_prefix('!') {
        (true, after)
    } else if let Some(after) = trimmed.strip_prefix("\\!") {
        (false, after)
    } else if let Some(after) = trimmed.strip_prefix("\\#") {
        (false, after)
    } else {
        (false, trimmed)
    };
    if rest.is_empty() {
        return None;
    }
    let (dir_only, without_trailing_slash) = if let Some(s) = rest.strip_suffix('/') {
        (true, s)
    } else {
        (false, rest)
    };
    if without_trailing_slash.is_empty() {
        return None;
    }
    let anchored = without_trailing_slash.contains('/');
    let glob = without_trailing_slash
        .strip_prefix('/')
        .unwrap_or(without_trailing_slash)
        .to_string();
    Some(NonConePattern {
        negated,
        dir_only,
        anchored,
        glob,
    })
}

fn non_cone_pattern_matches_candidate(pat: &NonConePattern, candidate: &str) -> bool {
    if pat.anchored {
        wildmatch_pathname(&pat.glob, candidate)
    } else {
        let basename = candidate
            .rsplit_once('/')
            .map_or(candidate, |(_, base)| base);
        wildmatch_segment(&pat.glob, basename)
    }
}

/// Git-style pathname glob matcher (`*` matches non-`/`, `?` matches single
/// non-`/`, `[...]` character classes, `**` matches zero or more path segments).
fn wildmatch_pathname(pattern: &str, text: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let txt_segs: Vec<&str> = text.split('/').collect();
    match_segments(&pat_segs, &txt_segs)
}

fn match_segments(pat_segs: &[&str], txt_segs: &[&str]) -> bool {
    // Iterative DP over segment indices avoids exponential backtracking on
    // repeated `**` patterns.
    let m = pat_segs.len();
    let n = txt_segs.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat_segs[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        let p = pat_segs[i - 1];
        for j in 1..=n {
            if p == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if dp[i - 1][j - 1] && wildmatch_segment(p, txt_segs[j - 1]) {
                dp[i][j] = true;
            }
        }
    }
    dp[m][n]
}

fn wildmatch_segment(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < txt.len() {
        if pi < pat.len() && pat[pi] == '\\' && pi + 1 < pat.len() {
            if txt[ti] == pat[pi + 1] {
                pi += 2;
                ti += 1;
                continue;
            }
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
            continue;
        } else if pi < pat.len() && pat[pi] == '?' {
            pi += 1;
            ti += 1;
            continue;
        } else if pi < pat.len() && pat[pi] == '[' {
            if let Some((matched, next_pi)) = match_char_class(&pat[pi..], txt[ti]) {
                if matched {
                    pi += next_pi;
                    ti += 1;
                    continue;
                }
            } else if txt[ti] == '[' {
                pi += 1;
                ti += 1;
                continue;
            }
        } else if pi < pat.len() && pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
            continue;
        }

        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_char_class(slice: &[char], ch: char) -> Option<(bool, usize)> {
    // slice[0] == '['
    if slice.len() < 2 {
        return None;
    }
    let mut i = 1usize;
    let negated = if i < slice.len() && (slice[i] == '!' || slice[i] == '^') {
        i += 1;
        true
    } else {
        false
    };
    let mut found = false;
    let start = i;
    while i < slice.len() {
        if slice[i] == ']' && i > start {
            return Some((if negated { !found } else { found }, i + 1));
        }
        let c1 = if slice[i] == '\\' && i + 1 < slice.len() {
            i += 1;
            slice[i]
        } else {
            slice[i]
        };
        if i + 2 < slice.len() && slice[i + 1] == '-' && slice[i + 2] != ']' {
            let mut end_idx = i + 2;
            let c2 = if slice[end_idx] == '\\' && end_idx + 1 < slice.len() {
                end_idx += 1;
                slice[end_idx]
            } else {
                slice[end_idx]
            };
            if c1 <= ch && ch <= c2 {
                found = true;
            }
            i = end_idx + 1;
        } else {
            if ch == c1 {
                found = true;
            }
            i += 1;
        }
    }
    None
}

/// Canonical path to the worktree's sparse-checkout pattern file
/// (`.libra/info/sparse-checkout` for the main worktree).
pub fn sparse_checkout_file_path(worktree_gitdir: &Path) -> PathBuf {
    worktree_gitdir.join("info").join("sparse-checkout")
}

#[cfg(unix)]
fn open_regular_nofollow(path: &Path) -> Result<File, SparseCheckoutError> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|source| {
            if source.raw_os_error() == Some(libc::ELOOP) {
                SparseCheckoutError::SymlinkRefused {
                    path: path.to_path_buf(),
                }
            } else {
                SparseCheckoutError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
    let meta = file.metadata().map_err(|source| SparseCheckoutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(SparseCheckoutError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_regular_nofollow(path: &Path) -> Result<File, SparseCheckoutError> {
    let meta = fs::symlink_metadata(path).map_err(|source| SparseCheckoutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(SparseCheckoutError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    if !meta.is_file() {
        return Err(SparseCheckoutError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|source| SparseCheckoutError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn ensure_dir_no_symlink(dir: &Path) -> Result<(), SparseCheckoutError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SparseCheckoutError::SymlinkRefused {
            path: dir.to_path_buf(),
        }),
        Ok(meta) if !meta.is_dir() => Err(SparseCheckoutError::NotDirectory {
            path: dir.to_path_buf(),
        }),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SparseCheckoutError::Io {
            path: dir.to_path_buf(),
            source,
        }),
    }
}

/// Read a bounded sparse-checkout rules file without following symlinks.
/// Returns `Ok(None)` when the file does not exist.
pub fn read_rules_file(
    path: &Path,
    cone_requested: bool,
) -> Result<Option<SparseCheckoutRules>, SparseCheckoutError> {
    if let Some(parent) = path.parent() {
        ensure_dir_no_symlink(parent)?;
    }
    let file = match open_regular_nofollow(path) {
        Ok(f) => f,
        Err(SparseCheckoutError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let meta = file.metadata().map_err(|source| SparseCheckoutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.len() > MAX_SPARSE_CHECKOUT_FILE_BYTES {
        return Err(SparseCheckoutError::FileTooLarge {
            path: path.to_path_buf(),
            size: meta.len(),
            limit: MAX_SPARSE_CHECKOUT_FILE_BYTES,
        });
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_SPARSE_CHECKOUT_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| SparseCheckoutError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_SPARSE_CHECKOUT_FILE_BYTES {
        return Err(SparseCheckoutError::FileTooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            limit: MAX_SPARSE_CHECKOUT_FILE_BYTES,
        });
    }
    let rules = SparseCheckoutRules::parse_bytes(&bytes, path, cone_requested)?;
    Ok(Some(rules))
}

/// Atomically persist sparse-checkout rules to `<worktree_gitdir>/info/sparse-checkout`,
/// refusing symlinks along `info/` and `sparse-checkout`.
pub fn write_rules_file(
    worktree_gitdir: &Path,
    rules: &SparseCheckoutRules,
) -> Result<PathBuf, SparseCheckoutError> {
    let info_dir = worktree_gitdir.join("info");
    ensure_dir_no_symlink(&info_dir)?;
    fs::create_dir_all(&info_dir).map_err(|source| SparseCheckoutError::Io {
        path: info_dir.clone(),
        source,
    })?;
    let target = info_dir.join("sparse-checkout");
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(SparseCheckoutError::SymlinkRefused { path: target });
        }
        if !meta.is_file() {
            return Err(SparseCheckoutError::NotRegularFile { path: target });
        }
    }
    let body = rules.to_file_contents();
    write_atomic(&target, body.as_bytes(), true).map_err(|source| SparseCheckoutError::Io {
        path: target.clone(),
        source,
    })?;
    Ok(target)
}

async fn read_config_bool_strict(key: &str, default: bool) -> Result<bool, SparseCheckoutError> {
    if let Some(override_entry) = current_cli_config_override_last(key) {
        let value = override_entry.to_config_kv_entry().value;
        return parse_git_config_bool(&value).ok_or_else(|| {
            SparseCheckoutError::ConfigInvalidBool {
                key: key.to_string(),
                value,
            }
        });
    }
    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key).await {
        Ok(Some(value)) => {
            parse_git_config_bool(&value).ok_or_else(|| SparseCheckoutError::ConfigInvalidBool {
                key: key.to_string(),
                value,
            })
        }
        Ok(None) => Ok(default),
        Err(err) => Err(SparseCheckoutError::ConfigRead {
            key: key.to_string(),
            detail: format!("{err:#}"),
        }),
    }
}

/// Read the active repository's sparse-checkout configuration (`core.sparseCheckout`,
/// `core.sparseCheckoutCone`, `index.sparse`) fail-closed across SQLite and Redb.
pub async fn read_config() -> Result<SparseCheckoutConfig, SparseCheckoutError> {
    let enabled = read_config_bool_strict(CONFIG_SPARSE_CHECKOUT, false).await?;
    let cone = read_config_bool_strict(CONFIG_SPARSE_CHECKOUT_CONE, true).await?;
    let sparse_index = read_config_bool_strict(CONFIG_INDEX_SPARSE, false).await?;
    Ok(SparseCheckoutConfig {
        enabled,
        cone,
        sparse_index,
    })
}

/// Load the currently active sparse-checkout rules for the current worktree.
///
/// Returns `Ok(None)` when `core.sparseCheckout` is false/unset (or in non-cone
/// mode when `info/sparse-checkout` does not exist yet).
pub async fn load_active_rules() -> Result<Option<SparseCheckoutRules>, SparseCheckoutError> {
    let cfg = read_config().await?;
    if !cfg.enabled {
        return Ok(None);
    }
    let worktree_gitdir =
        util::try_get_worktree_gitdir(None).map_err(|source| SparseCheckoutError::Io {
            path: PathBuf::from(util::ROOT_DIR),
            source,
        })?;
    let path = sparse_checkout_file_path(&worktree_gitdir);
    if let Some(rules) = read_rules_file(&path, cfg.cone)? {
        return Ok(Some(rules));
    }
    if cfg.cone {
        Ok(Some(SparseCheckoutRules::cone_root_only()))
    } else {
        Ok(None)
    }
}

/// Whether `advice.updateSparsePath` permits printing the `--sparse` hint lines.
pub async fn should_emit_update_sparse_path_advice() -> bool {
    read_config_bool_strict(CONFIG_ADVICE_UPDATE_SPARSE_PATH, true)
        .await
        .unwrap_or(true)
}

/// Format Git's standard stderr message when a command refuses to update paths
/// outside the sparse-checkout definition without `--sparse`.
pub fn format_update_sparse_path_message(paths: &[String], emit_advice: bool) -> String {
    let mut out = String::from(
        "The following paths and/or pathspecs matched paths that exist\n\
         outside of your sparse-checkout definition, so will not be\n\
         updated in the index:\n",
    );
    for path in paths {
        out.push_str(path);
        out.push('\n');
    }
    if emit_advice {
        out.push_str(
            "hint: If you intend to update such entries, try one of the following:\n\
             hint: * Use the --sparse option.\n\
             hint: * Disable or modify the sparsity rules.\n\
             hint: Disable this message with \"libra config set advice.updateSparsePath false\"\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cone_mode_matches_root_ancestors_and_recursive_subtrees() {
        let rules = SparseCheckoutRules::from_cone_dirs(&["b/sub".to_string()], false)
            .expect("valid cone dirs");
        assert_eq!(rules.mode(), SparseCheckoutMode::Cone);
        assert_eq!(rules.to_file_contents(), "/*\n!/*/\n/b/\n!/b/*/\n/b/sub/\n");
        assert!(rules.matches_path("root.txt"));
        assert!(rules.matches_path("b/direct.txt"));
        assert!(rules.matches_path("b/sub/leaf.txt"));
        assert!(rules.matches_path("b/sub/nested/deep.txt"));
        assert!(!rules.matches_path("a/file.txt"));
        assert!(!rules.matches_path("b/other/file.txt"));
        assert_eq!(rules.list_entries(), vec!["b/sub"]);
    }

    #[test]
    fn cone_mode_roundtrips_serialized_file() {
        let original = SparseCheckoutRules::from_cone_dirs(
            &[
                "/docs/".to_string(),
                "src/a/b".to_string(),
                "src/a/b/c".to_string(),
            ],
            false,
        )
        .expect("build cone rules");
        // `src/a/b/c` is subsumed by `src/a/b`.
        assert_eq!(original.list_entries(), vec!["docs", "src/a/b"]);

        let content = original.to_file_contents();
        let parsed = SparseCheckoutRules::parse_str(&content, true);
        assert_eq!(parsed.mode(), SparseCheckoutMode::Cone);
        assert!(!parsed.cone_fallback_warning());
        assert_eq!(parsed.list_entries(), vec!["docs", "src/a/b"]);
        assert!(parsed.matches_path("README.md"));
        assert!(parsed.matches_path("docs/guide/intro.md"));
        assert!(parsed.matches_path("src/lib.rs"));
        assert!(parsed.matches_path("src/a/mod.rs"));
        assert!(parsed.matches_path("src/a/b/deep/x.rs"));
        assert!(!parsed.matches_path("src/other/file.rs"));
    }

    #[test]
    fn cone_mode_rejects_wildcards_and_negation_unless_skip_checks() {
        assert!(SparseCheckoutRules::from_cone_dirs(&["!foo".to_string()], false).is_err());
        assert!(SparseCheckoutRules::from_cone_dirs(&["src/*".to_string()], false).is_err());
        assert!(SparseCheckoutRules::from_cone_dirs(&["../escape".to_string()], true).is_err());
        assert!(SparseCheckoutRules::from_cone_dirs(&["src/a".to_string()], false).is_ok());
    }

    #[test]
    fn non_cone_mode_matches_git_semantics() {
        let rules = SparseCheckoutRules::from_non_cone_patterns(&["a".to_string()]);
        assert_eq!(rules.mode(), SparseCheckoutMode::NonCone);
        assert!(rules.matches_path("a"));
        assert!(rules.matches_path("a/x"));
        assert!(rules.matches_path("b/a"));
        assert!(rules.matches_path("b/a/c"));
        assert!(!rules.matches_path("root.txt"));
        assert!(!rules.matches_path("b/y"));

        // Cone patterns evaluated in non-cone mode must produce identical results.
        let cone_as_non_cone = SparseCheckoutRules::from_non_cone_patterns(&[
            "/*".to_string(),
            "!/*/".to_string(),
            "/b/".to_string(),
            "!/b/*/".to_string(),
            "/b/sub/".to_string(),
        ]);
        assert!(cone_as_non_cone.matches_path("root.txt"));
        assert!(cone_as_non_cone.matches_path("b/y"));
        assert!(cone_as_non_cone.matches_path("b/sub/z"));
        assert!(!cone_as_non_cone.matches_path("a/x"));
        assert!(!cone_as_non_cone.matches_path("b/other/x"));
    }

    #[test]
    fn non_cone_double_star_and_negation() {
        let rules = SparseCheckoutRules::from_non_cone_patterns(&[
            "src/**/*.rs".to_string(),
            "!src/generated/".to_string(),
        ]);
        assert!(rules.matches_path("src/main.rs"));
        assert!(rules.matches_path("src/a/b/c.rs"));
        assert!(!rules.matches_path("src/generated/foo.rs"));
        assert!(!rules.matches_path("docs/readme.md"));
    }

    #[test]
    fn cone_requested_falls_back_to_non_cone_on_non_cone_file() {
        let parsed = SparseCheckoutRules::parse_str("a\n*.txt\n", true);
        assert_eq!(parsed.mode(), SparseCheckoutMode::NonCone);
        assert!(parsed.cone_fallback_warning());
        assert!(parsed.matches_path("a/x"));
        assert!(parsed.matches_path("notes.txt"));
        assert!(!parsed.matches_path("b/y"));
    }

    #[cfg(unix)]
    #[test]
    fn read_and_write_refuse_symlinked_sparse_checkout_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gitdir = tmp.path().join(".libra");
        let info_dir = gitdir.join("info");
        fs::create_dir_all(&info_dir).expect("mkdir info");
        let target = tmp.path().join("outside");
        fs::write(&target, "/*\n").expect("write outside");
        std::os::unix::fs::symlink(&target, info_dir.join("sparse-checkout"))
            .expect("create symlink");

        let read_err = read_rules_file(&info_dir.join("sparse-checkout"), true)
            .expect_err("symlink read must fail");
        assert!(matches!(
            read_err,
            SparseCheckoutError::SymlinkRefused { .. }
        ));

        let write_err = write_rules_file(&gitdir, &SparseCheckoutRules::cone_root_only())
            .expect_err("symlink write must fail");
        assert!(matches!(
            write_err,
            SparseCheckoutError::SymlinkRefused { .. }
        ));
    }
}
