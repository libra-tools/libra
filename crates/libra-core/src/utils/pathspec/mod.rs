//! Shared Git-style pathspec parsing and matching.
//!
//! This module intentionally covers the pathspec surface that is common across
//! read-only command filters first: plain path/directory prefixes, wildcard
//! patterns, and the high-value magic words `top`, `exclude`, `icase`,
//! `literal`, and `glob`.

use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use regex::{Regex, RegexBuilder};

use crate::utils::{attributes::AttributeState, util};

static LITERAL_PATHSPECS: AtomicBool = AtomicBool::new(false);

/// Process-wide Git `GIT_LITERAL_PATHSPECS` / `--literal-pathspecs` switch.
/// `apply_global_runtime_flags` resets this on every CLI invocation.
pub fn set_literal_pathspecs(enabled: bool) {
    LITERAL_PATHSPECS.store(enabled, Ordering::SeqCst);
}

pub fn literal_pathspecs() -> bool {
    LITERAL_PATHSPECS.load(Ordering::SeqCst)
}

/// Parse `GIT_LITERAL_PATHSPECS`. `1/true/yes/on` enable; `0/false/no/off`
/// and unset disable; any other value disables and returns `invalid`.
pub fn literal_pathspecs_from_env() -> (bool, Option<String>) {
    match std::env::var("GIT_LITERAL_PATHSPECS") {
        Err(_) => (false, None),
        Ok(raw) => {
            let folded = raw.trim().to_ascii_lowercase();
            match folded.as_str() {
                "1" | "true" | "yes" | "on" => (true, None),
                "0" | "false" | "no" | "off" | "" => (false, None),
                _ => (false, Some(raw)),
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PathspecError {
    #[error("unsupported pathspec magic '{magic}' in '{spec}'")]
    UnsupportedMagic { spec: String, magic: String },
    #[error("pathspec '{spec}' is outside repository at '{workdir}'")]
    OutsideRepository { spec: String, workdir: PathBuf },
    #[error("invalid pathspec pattern '{spec}': {detail}")]
    InvalidPattern { spec: String, detail: String },
}

/// Errors produced while parsing a `--pathspec-from-file` byte stream.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathspecFileError {
    #[error("pathspec list contains a non-UTF-8 entry")]
    InvalidUtf8,
    #[error("line is badly quoted: {detail}: {line}")]
    BadlyQuoted { line: String, detail: String },
}

/// Parse a Git `--pathspec-from-file` byte stream into UTF-8 pathspec strings.
///
/// Mirrors Git's `parse_pathspec_file`:
/// - When `nul` is `true`, entries are split on `\0` and kept verbatim (no
///   CR stripping and no C-style unquoting).
/// - When `nul` is `false`, entries are split on `\n` with a single preceding
///   `\r` stripped (CRLF), without requiring a trailing delimiter; lines
///   starting with `"` are C-style unquoted via [`crate::utils::text::decode_c_quoted`]
///   (malformed quotes fail with `line is badly quoted`).
/// - Empty entries (including `""` in non-NUL mode) are omitted.
pub fn parse_pathspec_file(data: &[u8], nul: bool) -> Result<Vec<String>, PathspecFileError> {
    let mut pathspecs = Vec::new();
    if nul {
        for entry in data.split(|byte| *byte == 0) {
            if let Some(text) = parse_pathspec_file_entry(entry, false)? {
                pathspecs.push(text);
            }
        }
    } else {
        for raw in data.split_inclusive(|byte| *byte == b'\n') {
            let entry = match raw.strip_suffix(b"\n") {
                Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
                None => raw,
            };
            if let Some(text) = parse_pathspec_file_entry(entry, true)? {
                pathspecs.push(text);
            }
        }
    }
    Ok(pathspecs)
}

fn parse_pathspec_file_entry(
    entry: &[u8],
    decode_quotes: bool,
) -> Result<Option<String>, PathspecFileError> {
    if entry.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(entry).map_err(|_| PathspecFileError::InvalidUtf8)?;
    if !decode_quotes {
        return Ok(Some(text.to_string()));
    }
    match crate::utils::text::decode_c_quoted(text) {
        Ok(Some(decoded)) => {
            if decoded.is_empty() {
                Ok(None)
            } else {
                Ok(Some(decoded))
            }
        }
        Ok(None) => Ok(Some(text.to_string())),
        Err(detail) => Err(PathspecFileError::BadlyQuoted {
            line: text.to_string(),
            detail,
        }),
    }
}

#[derive(Debug, Clone)]
pub struct PathspecSet {
    specs: Vec<Pathspec>,
    has_positive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathspecDepthRoot {
    path: PathBuf,
    literal_prefix_components: usize,
    icase: bool,
}

/// Single attribute match constraint parsed from `:(attr:...)` pathspec magic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrConstraint {
    /// Attribute must be explicitly set (`attr`).
    Set,
    /// Attribute must be explicitly unset (`-attr`).
    Unset,
    /// Attribute must have an exact string value (`attr=value`).
    Value(String),
    /// Attribute must be unspecified (`!attr`).
    Unspecified,
}

/// Attribute requirement attached to a `:(attr:...)` pathspec item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrMatch {
    pub name: String,
    pub constraint: AttrConstraint,
}

impl AttrMatch {
    /// Return whether `state` satisfies this attribute constraint.
    pub fn matches(&self, state: &AttributeState) -> bool {
        match &self.constraint {
            AttrConstraint::Set => matches!(state, AttributeState::Set),
            AttrConstraint::Unset => matches!(state, AttributeState::Unset),
            AttrConstraint::Unspecified => matches!(state, AttributeState::Unspecified),
            AttrConstraint::Value(expected) => {
                matches!(state, AttributeState::Value(actual) if actual == expected)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Pathspec {
    raw: String,
    normalized: String,
    matcher: PathMatcher,
    exclude: bool,
    icase: bool,
    has_long_magic: bool,
    attrs: Vec<AttrMatch>,
}

#[derive(Debug, Clone)]
enum PathMatcher {
    Prefix {
        literal_prefix: String,
        body: String,
        icase: bool,
    },
    Regex {
        literal_prefix: String,
        body: String,
        regex: Regex,
        icase: bool,
    },
}

#[derive(Debug, Clone, Default)]
struct Magic {
    top: bool,
    exclude: bool,
    icase: bool,
    literal: bool,
    glob: bool,
    has_long_magic: bool,
    attrs: Vec<AttrMatch>,
}

impl PathspecSet {
    pub fn from_workdir(
        raw_specs: &[String],
        current_dir: &Path,
        workdir: &Path,
    ) -> Result<Self, PathspecError> {
        Self::from_workdir_with_default_icase(raw_specs, current_dir, workdir, false)
    }

    pub fn from_workdir_with_default_icase(
        raw_specs: &[String],
        current_dir: &Path,
        workdir: &Path,
        default_icase: bool,
    ) -> Result<Self, PathspecError> {
        let specs = raw_specs
            .iter()
            .map(|raw| Pathspec::parse(raw, current_dir, workdir, default_icase))
            .collect::<Result<Vec<_>, _>>()?;
        let has_positive = specs.iter().any(|spec| !spec.exclude);
        Ok(Self {
            specs,
            has_positive,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// Whether the set contains at least one positive (non-exclude) spec.
    /// An exclude-only set's positive half is equivalent to the whole tree.
    pub fn has_positive(&self) -> bool {
        self.has_positive
    }

    /// Whether any spec in this set uses `:(attr:...)` magic.
    pub fn has_attr_magic(&self) -> bool {
        self.specs.iter().any(|spec| !spec.attrs.is_empty())
    }

    /// Whether this set is exactly one positive repository-root prefix and
    /// therefore selects the whole tree, including a legitimately empty tree.
    pub fn is_full_tree_match(&self) -> bool {
        matches!(
            self.specs.as_slice(),
            [Pathspec {
                normalized,
                matcher: PathMatcher::Prefix { .. },
                exclude: false,
                attrs,
                ..
            }] if normalized.is_empty() && attrs.is_empty()
        )
    }

    pub fn matches_path(&self, path: impl AsRef<Path>) -> bool {
        let path_ref = path.as_ref();
        if self.has_attr_magic() {
            return self.matches_path_with_attrs(path_ref, |candidate, attr_name| {
                crate::utils::attributes::attribute_state_for_path(attr_name, candidate)
                    .unwrap_or(AttributeState::Unspecified)
            });
        }
        if self.specs.is_empty() {
            return true;
        }

        let normalized = normalize_candidate(path_ref);
        let positive = if self.has_positive {
            self.specs
                .iter()
                .any(|spec| !spec.exclude && spec.matcher.matches(&normalized))
        } else {
            true
        };
        positive
            && !self
                .specs
                .iter()
                .any(|spec| spec.exclude && spec.matcher.matches(&normalized))
    }

    /// Match `path` against this pathspec set, evaluating any `:(attr:...)`
    /// constraints with `eval_attr(path, attr_name)`.
    pub fn matches_path_with_attrs<F>(&self, path: impl AsRef<Path>, mut eval_attr: F) -> bool
    where
        F: FnMut(&Path, &str) -> AttributeState,
    {
        if self.specs.is_empty() {
            return true;
        }

        let raw_path = path.as_ref();
        let normalized = normalize_candidate(raw_path);
        let positive = if self.has_positive {
            self.specs.iter().any(|spec| {
                !spec.exclude && spec.matches_with_attrs(&normalized, raw_path, &mut eval_attr)
            })
        } else {
            true
        };
        positive
            && !self.specs.iter().any(|spec| {
                spec.exclude && spec.matches_with_attrs(&normalized, raw_path, &mut eval_attr)
            })
    }

    pub fn unmatched_positive<I, P>(&self, paths: I) -> Option<&str>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let normalized = paths
            .into_iter()
            .map(|path| normalize_candidate(path.as_ref()))
            .collect::<Vec<_>>();
        self.specs
            .iter()
            .filter(|spec| !spec.exclude)
            .find(|spec| {
                !normalized
                    .iter()
                    .any(|path| spec.matcher.matches(path.as_str()))
            })
            .map(|spec| spec.raw.as_str())
    }

    pub fn unmatched_positive_specs<I, P>(&self, paths: I) -> Vec<&str>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let normalized = paths
            .into_iter()
            .map(|path| normalize_candidate(path.as_ref()))
            .collect::<Vec<_>>();
        self.specs
            .iter()
            .filter(|spec| !spec.exclude)
            .filter(|spec| {
                !normalized
                    .iter()
                    .any(|path| spec.matcher.matches(path.as_str()))
            })
            .map(|spec| spec.raw.as_str())
            .collect()
    }

    /// Return the normalized workdir-relative match path (magic stripped,
    /// current-dir prefix applied) and its case-fold flag for a raw positive
    /// spec, or `None` when no positive spec carries that raw spelling. Read-
    /// only: matching semantics are untouched. Used by `add --dry-run
    /// --ignore-missing` to classify unmatched pathspecs against ignore rules.
    ///
    /// Limitation: the ignore engine matches case-sensitively, so a caller that
    /// forwards the path to `should_ignore` cannot honor the returned `icase`
    /// flag (the M-MISS M10 row is therefore only asserted under
    /// `core.ignorecase`).
    pub fn positive_spec_match_path(&self, raw: &str) -> Option<(&str, bool)> {
        self.specs
            .iter()
            .find(|spec| !spec.exclude && spec.raw == raw)
            .map(|spec| (spec.normalized.as_str(), spec.icase))
    }

    /// Whether `raw` is a positive pathspec that normalizes to the repository
    /// root without any `:(...)` long-form magic (ADR-EMPTY-01, issues/662).
    ///
    /// Accepts root-resolving plain specs such as `.` at the repository root,
    /// `..` from a direct child directory, and the short top magic `:/`.
    /// Rejects `:(top).`, `:(literal).`, `:(glob).`, `:(icase).`, `:(exclude).`,
    /// exclude short magic, and any spec that resolves to a non-root path.
    pub fn is_plain_repo_root_positive(&self, raw: &str) -> bool {
        self.specs.iter().any(|spec| {
            !spec.exclude && !spec.has_long_magic && spec.normalized.is_empty() && spec.raw == raw
        })
    }

    /// Whether the pathspec set is empty or consists exclusively of plain
    /// repository-root positive pathspecs (ADR-EMPTY-02, issues/662).
    ///
    /// Returns `false` for exclude-only sets such as `:(exclude).` so they keep
    /// their existing `save_index` path rather than taking the empty-repo no-op
    /// early return.
    pub fn all_plain_repo_root_positive_or_empty(&self) -> bool {
        self.specs
            .iter()
            .all(|spec| !spec.exclude && !spec.has_long_magic && spec.normalized.is_empty())
    }

    /// Return plain positive prefix pathspecs that can be passed to older
    /// command engines as a pre-filter without changing behavior.
    pub fn plain_positive_prefixes(&self) -> Option<Vec<PathBuf>> {
        if self
            .specs
            .iter()
            .any(|spec| spec.exclude || !spec.attrs.is_empty())
        {
            return None;
        }
        let mut prefixes = Vec::new();
        for spec in &self.specs {
            match &spec.matcher {
                PathMatcher::Prefix { icase, .. } if !icase => {
                    prefixes.push(if spec.normalized.is_empty() {
                        PathBuf::from(".")
                    } else {
                        PathBuf::from(&spec.normalized)
                    });
                }
                _ => return None,
            }
        }
        Some(prefixes)
    }

    pub fn positive_prefixes(&self) -> Vec<PathBuf> {
        self.specs
            .iter()
            .filter(|spec| !spec.exclude)
            .filter_map(|spec| match &spec.matcher {
                PathMatcher::Prefix { .. } => Some(if spec.normalized.is_empty() {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(&spec.normalized)
                }),
                PathMatcher::Regex { .. } => None,
            })
            .collect()
    }

    /// Return positive non-wildcard prefix roots carrying their literal cwd
    /// prefix boundary (for consumers like `rm` and `grep` that distinguish
    /// prefix specs from wildcard specs under `:(icase)`).
    pub fn positive_prefix_roots(&self) -> Vec<PathspecDepthRoot> {
        self.specs
            .iter()
            .filter(|spec| !spec.exclude && matches!(spec.matcher, PathMatcher::Prefix { .. }))
            .map(Pathspec::depth_root)
            .collect()
    }

    pub fn positive_depth_roots(&self) -> Vec<PathspecDepthRoot> {
        self.specs
            .iter()
            .filter(|spec| !spec.exclude)
            .map(Pathspec::depth_root)
            .collect()
    }
}

impl PathspecDepthRoot {
    pub fn case_sensitive(path: PathBuf) -> Self {
        let literal_prefix_components = count_path_components(&path);
        Self {
            path,
            literal_prefix_components,
            icase: false,
        }
    }

    pub fn with_literal_prefix(
        path: PathBuf,
        literal_prefix_components: usize,
        icase: bool,
    ) -> Self {
        let total = count_path_components(&path);
        let literal_prefix_components = if icase {
            literal_prefix_components.min(total)
        } else {
            total
        };
        Self {
            path,
            literal_prefix_components,
            icase,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn icase(&self) -> bool {
        self.icase
    }

    /// Number of leading path components inherited from the caller's cwd that
    /// must be matched literally (case-sensitively) even when `icase()` is true.
    pub fn literal_prefix_components(&self) -> usize {
        self.literal_prefix_components
    }

    /// Leading workdir-relative literal prefix of this depth root.
    pub fn literal_prefix(&self) -> PathBuf {
        let mut out = PathBuf::new();
        let mut taken = 0usize;
        for component in self.path.components() {
            if matches!(component, Component::CurDir) {
                continue;
            }
            if taken >= self.literal_prefix_components {
                break;
            }
            out.push(component.as_os_str());
            taken += 1;
        }
        out
    }

    /// Narrowest case-sensitive filesystem directory root guaranteed to contain
    /// every path matched by this depth root (empty `PathBuf` means repository
    /// root).
    pub fn safe_case_sensitive_root(&self) -> PathBuf {
        if !self.icase {
            self.path.clone()
        } else {
            self.literal_prefix()
        }
    }

    /// Whether `candidate` equals this depth root or lies inside it, matching
    /// the leading `literal_prefix_components` case-sensitively and the
    /// remaining body according to `self.icase`.
    pub fn matches_path(&self, candidate: impl AsRef<Path>) -> bool {
        let candidate = normalize_candidate(candidate.as_ref());
        let (literal_prefix, body) = self.split_slash_parts();
        match_literal_prefix_and_body(&literal_prefix, &body, &candidate, self.icase)
    }

    /// Whether `candidate` matches this depth root path itself (not a strict
    /// descendant), honoring the literal cwd prefix boundary.
    pub fn matches_exact_path(&self, candidate: impl AsRef<Path>) -> bool {
        let candidate = normalize_candidate(candidate.as_ref());
        let (literal_prefix, body) = self.split_slash_parts();
        if literal_prefix.is_empty() && body.is_empty() {
            return candidate.is_empty();
        }
        if literal_prefix.is_empty() {
            return if self.icase {
                candidate.to_lowercase() == body.to_lowercase()
            } else {
                candidate == body
            };
        }
        if body.is_empty() {
            return candidate == literal_prefix;
        }
        strip_literal_prefix(&candidate, &literal_prefix).is_some_and(|rest| {
            if self.icase {
                rest.to_lowercase() == body.to_lowercase()
            } else {
                rest == body
            }
        })
    }

    fn split_slash_parts(&self) -> (String, String) {
        let normalized = normalize_candidate(&self.path);
        if normalized.is_empty() {
            return (String::new(), String::new());
        }
        let parts: Vec<&str> = normalized.split('/').collect();
        let split_at = self.literal_prefix_components.min(parts.len());
        (parts[..split_at].join("/"), parts[split_at..].join("/"))
    }
}

impl Pathspec {
    fn parse(
        raw: &str,
        current_dir: &Path,
        workdir: &Path,
        default_icase: bool,
    ) -> Result<Self, PathspecError> {
        let force_literal = literal_pathspecs();
        let (magic, body) = if force_literal {
            (
                Magic {
                    literal: true,
                    ..Magic::default()
                },
                raw,
            )
        } else {
            parse_magic(raw)?
        };
        let resolved = resolve_body(raw, body, magic.top, current_dir, workdir)?;
        let icase = magic.icase || default_icase;
        let (literal_prefix, body_suffix) = if default_icase && !magic.icase {
            (String::new(), resolved.normalized.clone())
        } else {
            (resolved.literal_prefix, resolved.body_suffix)
        };
        let matcher = if force_literal || magic.literal || !has_wildcard(&body_suffix) {
            PathMatcher::Prefix {
                literal_prefix,
                body: body_suffix,
                icase,
            }
        } else {
            let regex = compile_pattern(raw, &body_suffix, magic.glob, icase)?;
            PathMatcher::Regex {
                literal_prefix,
                body: body_suffix,
                regex,
                icase,
            }
        };
        Ok(Self {
            raw: raw.to_string(),
            normalized: resolved.normalized,
            matcher,
            exclude: magic.exclude,
            icase,
            has_long_magic: magic.has_long_magic,
            attrs: magic.attrs,
        })
    }

    fn matches_with_attrs<F>(&self, normalized: &str, raw_path: &Path, eval_attr: &mut F) -> bool
    where
        F: FnMut(&Path, &str) -> AttributeState,
    {
        if !self.matcher.matches(normalized) {
            return false;
        }
        self.attrs
            .iter()
            .all(|attr| attr.matches(&eval_attr(raw_path, &attr.name)))
    }

    fn depth_root(&self) -> PathspecDepthRoot {
        match &self.matcher {
            PathMatcher::Prefix {
                literal_prefix,
                icase,
                ..
            } => {
                let path = PathBuf::from(&self.normalized);
                let lit_components = if *icase {
                    slash_component_count(literal_prefix)
                } else {
                    count_path_components(&path)
                };
                PathspecDepthRoot {
                    path,
                    literal_prefix_components: lit_components,
                    icase: *icase,
                }
            }
            PathMatcher::Regex {
                literal_prefix,
                body,
                icase,
                ..
            } => {
                let body_base = wildcard_base(body);
                let path = if literal_prefix.is_empty() {
                    body_base
                } else if body_base.as_os_str().is_empty() {
                    PathBuf::from(literal_prefix)
                } else {
                    PathBuf::from(literal_prefix).join(body_base)
                };
                let lit_components = if *icase {
                    slash_component_count(literal_prefix)
                } else {
                    count_path_components(&path)
                };
                PathspecDepthRoot {
                    path,
                    literal_prefix_components: lit_components,
                    icase: *icase,
                }
            }
        }
    }
}

impl PathMatcher {
    fn matches(&self, path: &str) -> bool {
        match self {
            Self::Prefix {
                literal_prefix,
                body,
                icase,
            } => match_literal_prefix_and_body(literal_prefix, body, path, *icase),
            Self::Regex {
                literal_prefix,
                body,
                regex,
                icase,
            } => {
                if literal_prefix.is_empty() {
                    prefix_matches(body, path, *icase) || regex.is_match(path)
                } else {
                    strip_literal_prefix(path, literal_prefix).is_some_and(|rest| {
                        prefix_matches(body, rest, *icase) || regex.is_match(rest)
                    })
                }
            }
        }
    }
}

fn parse_magic(raw: &str) -> Result<(Magic, &str), PathspecError> {
    let Some(rest) = raw.strip_prefix(':') else {
        return Ok((Magic::default(), raw));
    };

    if let Some(after_top) = rest.strip_prefix('/') {
        let magic = Magic {
            top: true,
            ..Magic::default()
        };
        return Ok((magic, after_top));
    }

    if let Some(after_exclude) = rest.strip_prefix('!').or_else(|| rest.strip_prefix('^')) {
        let magic = Magic {
            exclude: true,
            ..Magic::default()
        };
        return Ok((magic, after_exclude));
    }

    let Some(long) = rest.strip_prefix('(') else {
        return Ok((Magic::default(), raw));
    };
    let Some(close) = find_unescaped_close_paren(long) else {
        return Err(PathspecError::InvalidPattern {
            spec: raw.to_string(),
            detail: "missing ')' after pathspec magic".to_string(),
        });
    };

    let mut magic = Magic {
        has_long_magic: true,
        ..Magic::default()
    };
    let magic_words = &long[..close];
    if !magic_words.is_empty() {
        for word in split_unescaped(magic_words, ',') {
            if let Some(attr_spec) = word.strip_prefix("attr:") {
                parse_attr_magic_spec(raw, attr_spec, &mut magic.attrs)?;
                continue;
            }
            match word {
                "top" => magic.top = true,
                "exclude" => magic.exclude = true,
                "icase" => magic.icase = true,
                "literal" => magic.literal = true,
                "glob" => magic.glob = true,
                other => {
                    return Err(PathspecError::UnsupportedMagic {
                        spec: raw.to_string(),
                        magic: other.to_string(),
                    });
                }
            }
        }
    }

    Ok((magic, &long[close + 1..]))
}

/// Find the closing `)` of a `:(...)` pathspec magic block, respecting
/// backslash escapes inside `attr:...` values (e.g. `:(attr:val=a\)b)`).
fn find_unescaped_close_paren(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b')' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Split `input` on unescaped occurrences of ASCII byte `delim`.
fn split_unescaped(input: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == delim {
            parts.push(&input[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    parts.push(&input[start..]);
    parts
}

/// Unescape `\<ch>` sequences in an attribute value parsed from `:(attr:...)`.
fn unescape_attr_value(raw_spec: &str, value: &str) -> Result<String, PathspecError> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(next) = chars.next() else {
                return Err(PathspecError::InvalidPattern {
                    spec: raw_spec.to_string(),
                    detail: "trailing backslash in attr magic value".to_string(),
                });
            };
            out.push(next);
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

/// Validate an attribute name against Git's `attr_name_valid` rules.
fn is_valid_attr_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if first == b'-' {
        return false;
    }
    let valid_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    valid_byte(first) && bytes.all(valid_byte)
}

/// Parse one `attr:<SPEC>` magic word (Git `pathspec.c:parse_attr_match`).
fn parse_attr_magic_spec(
    raw_spec: &str,
    attr_spec: &str,
    out: &mut Vec<AttrMatch>,
) -> Result<(), PathspecError> {
    let mut count = 0usize;
    for token in split_unescaped(attr_spec, ' ') {
        if token.is_empty() {
            continue;
        }
        let (name, constraint) = if let Some(rest) = token.strip_prefix('-') {
            if rest.contains('=') {
                return Err(PathspecError::InvalidPattern {
                    spec: raw_spec.to_string(),
                    detail: format!("invalid unset attr '{token}': cannot specify a value"),
                });
            }
            (rest, AttrConstraint::Unset)
        } else if let Some(rest) = token.strip_prefix('!') {
            if rest.contains('=') {
                return Err(PathspecError::InvalidPattern {
                    spec: raw_spec.to_string(),
                    detail: format!("invalid unspecified attr '{token}': cannot specify a value"),
                });
            }
            (rest, AttrConstraint::Unspecified)
        } else if let Some((name, raw_val)) = token.split_once('=') {
            let val = unescape_attr_value(raw_spec, raw_val)?;
            (name, AttrConstraint::Value(val))
        } else {
            (token, AttrConstraint::Set)
        };

        if !is_valid_attr_name(name) {
            return Err(PathspecError::InvalidPattern {
                spec: raw_spec.to_string(),
                detail: format!("invalid attribute name '{name}' in attr pathspec magic"),
            });
        }

        out.push(AttrMatch {
            name: name.to_string(),
            constraint,
        });
        count += 1;
    }

    if count == 0 {
        return Err(PathspecError::InvalidPattern {
            spec: raw_spec.to_string(),
            detail: "attr pathspec magic requires at least one attribute".to_string(),
        });
    }

    Ok(())
}

struct ResolvedBody {
    normalized: String,
    literal_prefix: String,
    body_suffix: String,
}

/// Resolve a pathspec body against `current_dir`/`workdir` while returning the
/// split `(literal_cwd_prefix, body_suffix)` so callers such as directory
/// collapse matchers preserve case-sensitive cwd prefixes under `:(icase)`.
pub fn resolve_literal_cwd_parts(
    raw: &str,
    body: &str,
    top: bool,
    current_dir: &Path,
    workdir: &Path,
) -> Result<(String, String), PathspecError> {
    let resolved = resolve_body(raw, body, top, current_dir, workdir)?;
    Ok((resolved.literal_prefix, resolved.body_suffix))
}

/// Return whether a plain path argument resolves outside `workdir` (`DIFF-45`).
///
/// Pathspec magic prefixes (`:(...)`, `:/`, `:!`, `:^`) return `false` so they
/// remain handled by the normal pathspec parser rather than triggering implicit
/// `--no-index` comparison.
pub fn is_path_outside_workdir(raw: &str, current_dir: &Path, workdir: &Path) -> bool {
    if raw.starts_with(":(")
        || raw.starts_with(":/")
        || raw.starts_with(":!")
        || raw.starts_with(":^")
    {
        return false;
    }
    let body_path = Path::new(raw);
    let absolute = if body_path.is_absolute() {
        body_path.to_path_buf()
    } else {
        current_dir.join(body_path)
    };
    let normalized_abs = normalize_lexical(&absolute);
    let normalized_workdir = normalize_lexical(workdir);
    !util::is_sub_path(&normalized_abs, &normalized_workdir)
}

fn resolve_body(
    raw: &str,
    body: &str,
    top: bool,
    current_dir: &Path,
    workdir: &Path,
) -> Result<ResolvedBody, PathspecError> {
    let body_path = Path::new(body);
    let base = if top { workdir } else { current_dir };
    let absolute = if body_path.is_absolute() {
        body_path.to_path_buf()
    } else {
        base.join(body_path)
    };
    let normalized_abs = normalize_lexical(&absolute);
    let normalized_workdir = normalize_lexical(workdir);
    if !util::is_sub_path(&normalized_abs, &normalized_workdir) {
        return Err(PathspecError::OutsideRepository {
            spec: raw.to_string(),
            workdir: workdir.to_path_buf(),
        });
    }
    let relative =
        util::try_to_relative(&normalized_abs, &normalized_workdir).ok_or_else(|| {
            PathspecError::InvalidPattern {
                spec: raw.to_string(),
                detail: "failed to relativize pathspec to repository root".to_string(),
            }
        })?;
    let normalized = normalize_pattern(relative);

    let lit_components = if top || body_path.is_absolute() {
        0
    } else {
        let cwd_norm = normalize_lexical(current_dir);
        if util::is_sub_path(&cwd_norm, &normalized_workdir) {
            let cwd_rel = util::try_to_relative(&cwd_norm, &normalized_workdir)
                .map(normalize_pattern)
                .unwrap_or_default();
            let initial_len = slash_component_count(&cwd_rel);
            let mut stack_len = initial_len as isize;
            let mut lit_len = initial_len;
            for component in body_path.components() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        stack_len -= 1;
                        if stack_len < 0 {
                            lit_len = 0;
                        } else {
                            lit_len = lit_len.min(stack_len as usize);
                        }
                    }
                    Component::Normal(_) => {
                        stack_len += 1;
                    }
                    Component::RootDir | Component::Prefix(_) => {
                        lit_len = 0;
                    }
                }
            }
            lit_len
        } else {
            0
        }
    };

    let (literal_prefix, body_suffix) = if lit_components == 0 || normalized.is_empty() {
        (String::new(), normalized.clone())
    } else {
        let parts: Vec<&str> = normalized.split('/').collect();
        let split_at = lit_components.min(parts.len());
        (parts[..split_at].join("/"), parts[split_at..].join("/"))
    };

    Ok(ResolvedBody {
        normalized,
        literal_prefix,
        body_suffix,
    })
}

fn slash_component_count(normalized: &str) -> usize {
    if normalized.is_empty() {
        0
    } else {
        normalized.split('/').count()
    }
}

fn count_path_components(path: &Path) -> usize {
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .count()
}

fn strip_literal_prefix<'a>(path: &'a str, literal_prefix: &str) -> Option<&'a str> {
    path.strip_prefix(literal_prefix)?.strip_prefix('/')
}

fn match_literal_prefix_and_body(
    literal_prefix: &str,
    body: &str,
    path: &str,
    icase: bool,
) -> bool {
    if literal_prefix.is_empty() {
        return prefix_matches(body, path, icase);
    }
    if body.is_empty() {
        return prefix_matches(literal_prefix, path, false);
    }
    strip_literal_prefix(path, literal_prefix).is_some_and(|rest| prefix_matches(body, rest, icase))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Path::new(component.as_os_str())),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn normalize_pattern(path: PathBuf) -> String {
    let mut text = path_to_slash_string(&path);
    while let Some(stripped) = text.strip_prefix("./") {
        text = stripped.to_string();
    }
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if text == "." { String::new() } else { text }
}

fn normalize_candidate(path: &Path) -> String {
    normalize_pattern(path.to_path_buf())
}

fn path_to_slash_string(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(os_to_string(part)),
            Component::CurDir => None,
            Component::ParentDir => Some("..".to_string()),
            Component::RootDir | Component::Prefix(_) => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn os_to_string(value: &OsStr) -> String {
    value.to_string_lossy().replace('\\', "/")
}

fn has_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

fn wildcard_base(pattern: &str) -> PathBuf {
    let mut base = PathBuf::new();
    for component in Path::new(pattern).components() {
        match component {
            Component::Normal(part) if !has_wildcard(&os_to_string(part)) => base.push(part),
            Component::CurDir => {}
            _ => break,
        }
    }
    base
}

fn prefix_matches(pattern: &str, path: &str, icase: bool) -> bool {
    if pattern.is_empty() {
        return true;
    }
    if icase {
        let pattern = pattern.to_lowercase();
        let path = path.to_lowercase();
        return path == pattern
            || path
                .strip_prefix(pattern.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
    }
    path == pattern
        || path
            .strip_prefix(pattern)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn compile_pattern(
    raw: &str,
    pattern: &str,
    glob: bool,
    icase: bool,
) -> Result<Regex, PathspecError> {
    let regex = wildcard_to_regex(pattern, glob);
    RegexBuilder::new(&regex)
        .case_insensitive(icase)
        .build()
        .map_err(|error| PathspecError::InvalidPattern {
            spec: raw.to_string(),
            detail: error.to_string(),
        })
}

fn wildcard_to_regex(pattern: &str, glob: bool) -> String {
    let mut out = String::from("^");
    let chars = pattern.chars().collect::<Vec<_>>();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if glob {
                    if chars.get(i + 1) == Some(&'*') {
                        out.push_str(".*");
                        i += 2;
                    } else {
                        out.push_str("[^/]*");
                        i += 1;
                    }
                } else {
                    out.push_str(".*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str(if glob { "[^/]" } else { "." });
                i += 1;
            }
            '[' => {
                let (class, consumed) = char_class(&chars[i..]);
                out.push_str(&class);
                i += consumed;
            }
            ch => {
                out.push_str(&regex::escape(&ch.to_string()));
                i += 1;
            }
        }
    }
    out.push('$');
    out
}

fn char_class(chars: &[char]) -> (String, usize) {
    let Some(close) = chars.iter().skip(1).position(|ch| *ch == ']') else {
        return (regex::escape("["), 1);
    };
    let close = close + 1;
    let mut class = String::from("[");
    for (idx, ch) in chars[1..close].iter().enumerate() {
        if idx == 0 && matches!(*ch, '!' | '^') {
            class.push('^');
        } else if *ch == '\\' {
            class.push_str("\\\\");
        } else {
            class.push(*ch);
        }
    }
    class.push(']');
    (class, close + 1)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static PARSE_LOCK: Mutex<()> = Mutex::new(());

    fn set(raw: &[&str], cwd: &str) -> PathspecSet {
        let _guard = PARSE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let workdir = Path::new("/repo");
        let cwd = workdir.join(cwd);
        PathspecSet::from_workdir(
            &raw.iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>(),
            &cwd,
            workdir,
        )
        .expect("pathspec compiles")
    }

    #[test]
    fn plain_pathspec_matches_directory_prefix() {
        let specs = set(&["src"], "");
        assert!(specs.matches_path("src/main.rs"));
        assert!(specs.matches_path("src"));
        assert!(!specs.matches_path("srcfoo/main.rs"));
    }

    #[test]
    fn repository_root_is_the_only_full_tree_match() {
        let workdir = Path::new("/repo");
        let root = PathspecSet::from_workdir(&[".".to_string()], workdir, workdir).unwrap();
        assert!(root.is_full_tree_match());

        let missing =
            PathspecSet::from_workdir(&["missing".to_string()], workdir, workdir).unwrap();
        assert!(!missing.is_full_tree_match());

        let root_plus_missing =
            PathspecSet::from_workdir(&[".".to_string(), "missing".to_string()], workdir, workdir)
                .unwrap();
        assert!(!root_plus_missing.is_full_tree_match());
    }

    #[test]
    fn top_magic_ignores_current_directory() {
        let specs = set(&[":(top)README.md"], "src");
        assert!(specs.matches_path("README.md"));
        assert!(!specs.matches_path("src/README.md"));
    }

    #[test]
    fn exclude_magic_removes_matches_after_positive_selection() {
        let specs = set(&["src", ":(exclude)src/generated.rs"], "");
        assert!(specs.matches_path("src/main.rs"));
        assert!(!specs.matches_path("src/generated.rs"));
    }

    #[test]
    fn icase_and_literal_magic_are_honored() {
        let icase = set(&[":(icase)src/readme.md"], "");
        assert!(icase.matches_path("SRC/README.MD"));

        let literal = set(&[":(literal)*.rs"], "");
        assert!(literal.matches_path("*.rs"));
        assert!(!literal.matches_path("src/main.rs"));
    }

    #[test]
    fn default_wildcard_crosses_slash_but_glob_wildcard_does_not() {
        let default = set(&["*.rs"], "");
        assert!(default.matches_path("src/main.rs"));

        let glob = set(&[":(glob)*.rs"], "");
        assert!(!glob.matches_path("src/main.rs"));
        assert!(glob.matches_path("main.rs"));
    }

    #[test]
    fn wildcard_pathspecs_also_match_exact_metachar_paths() {
        let specs = set(&["literal/[abc].txt"], "");
        assert!(specs.matches_path("literal/[abc].txt"));
        assert!(specs.matches_path("literal/a.txt"));
        assert!(!specs.matches_path("literal/d.txt"));

        let directory = set(&["literal/[abc]"], "");
        assert!(directory.matches_path("literal/[abc]/child.txt"));
        assert!(directory.matches_path("literal/a"));
    }

    #[test]
    fn relative_specs_are_resolved_from_cwd() {
        let specs = set(&["*.rs"], "src");
        assert!(specs.matches_path("src/main.rs"));
        assert!(!specs.matches_path("main.rs"));
    }

    #[test]
    fn positive_depth_roots_use_fixed_prefix_before_wildcards() {
        let specs = set(&[":(glob)src/*.rs", ":(exclude)src/generated.rs"], "");
        assert_eq!(
            specs.positive_depth_roots(),
            vec![PathspecDepthRoot::case_sensitive(PathBuf::from("src"))]
        );

        let root_glob = set(&["*.rs"], "");
        assert_eq!(
            root_glob.positive_depth_roots(),
            vec![PathspecDepthRoot::case_sensitive(PathBuf::new())]
        );
    }

    #[test]
    fn positive_depth_roots_preserve_icase_magic() {
        let specs = set(&[":(icase)src/case.txt"], "");
        assert_eq!(
            specs.positive_depth_roots(),
            vec![PathspecDepthRoot {
                path: PathBuf::from("src/case.txt"),
                literal_prefix_components: 0,
                icase: true,
            }]
        );
    }

    fn with_literal_mode<T>(enabled: bool, body: impl FnOnce() -> T) -> T {
        let _guard = PARSE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let previous = literal_pathspecs();
        set_literal_pathspecs(enabled);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        set_literal_pathspecs(previous);
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn parse_at_root(raw: &[&str]) -> PathspecSet {
        let workdir = Path::new("/repo");
        PathspecSet::from_workdir(
            &raw.iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>(),
            workdir,
            workdir,
        )
        .expect("pathspec compiles")
    }

    #[test]
    fn literal_mode_disables_glob_and_magic() {
        with_literal_mode(true, || {
            let specs = parse_at_root(&["*.txt"]);
            assert!(specs.matches_path("*.txt"));
            assert!(!specs.matches_path("x.txt"));

            let magic = parse_at_root(&[":(glob)*.txt"]);
            assert!(magic.matches_path(":(glob)*.txt"));
            assert!(!magic.matches_path("foo.txt"));
        });
        with_literal_mode(false, || {
            let specs = parse_at_root(&["*.txt"]);
            assert!(specs.matches_path("x.txt"));
        });
    }

    #[test]
    fn positive_spec_match_path_normalizes_and_preserves_icase() {
        // Plain spec at the workdir root: no magic, no prefix, case-sensitive.
        let root = set(&["a.txt"], "");
        assert_eq!(
            root.positive_spec_match_path("a.txt"),
            Some(("a.txt", false))
        );

        // Relative specs are resolved from the current directory prefix.
        let sub = set(&["a.txt"], "sub");
        assert_eq!(
            sub.positive_spec_match_path("a.txt"),
            Some(("sub/a.txt", false))
        );

        // :(top) anchors at the workdir root regardless of cwd.
        let top = set(&[":(top)README.md"], "src");
        assert_eq!(
            top.positive_spec_match_path(":(top)README.md"),
            Some(("README.md", false))
        );

        // :(literal) keeps wildcard characters verbatim.
        let literal = set(&[":(literal)we*ird.txt"], "");
        assert_eq!(
            literal.positive_spec_match_path(":(literal)we*ird.txt"),
            Some(("we*ird.txt", false))
        );

        // :(icase) surfaces the case-fold flag.
        let icase = set(&[":(icase)X.log"], "");
        assert_eq!(
            icase.positive_spec_match_path(":(icase)X.log"),
            Some(("X.log", true))
        );

        // :(glob) keeps the raw match body (wildcard intact), no case-fold.
        let glob = set(&[":(glob)foo.*"], "");
        assert_eq!(
            glob.positive_spec_match_path(":(glob)foo.*"),
            Some(("foo.*", false))
        );

        // Unknown raw spelling (or an exclude-only spec) yields None.
        let missing = set(&["a.txt"], "");
        assert_eq!(missing.positive_spec_match_path("b.txt"), None);
        let excluded = set(&[":(exclude)a.txt"], "");
        assert_eq!(excluded.positive_spec_match_path(":(exclude)a.txt"), None);
    }

    #[test]
    fn lf08_matcher_and_projection() {
        // 1. Subdirectory :(icase) keeps cwd prefix literal and folds only body.
        let sub_icase = set(&[":(icase)bar"], "fOo");
        assert!(sub_icase.matches_path("fOo/bar"));
        assert!(sub_icase.matches_path("fOo/BaR/file.txt"));
        assert!(!sub_icase.matches_path("foo/bar"));
        assert!(!sub_icase.matches_path("FOO/bar/x"));
        assert!(!sub_icase.matches_path("fOo/bar2"));

        // 2. unmatched_positive honors the literal cwd boundary.
        assert_eq!(
            sub_icase.unmatched_positive(["foo/bar", "FOO/BAR"]),
            Some(":(icase)bar")
        );
        assert_eq!(
            sub_icase.unmatched_positive(["foo/bar", "fOo/BaR/file.txt"]),
            None
        );

        // 3. Multi-pathspec (TC-3401): :(icase)bar + ../bar from fOo.
        let multi = set(&[":(icase)bar", "../bar"], "fOo");
        assert!(multi.matches_path("fOo/bar"));
        assert!(multi.matches_path("fOo/BaR/file.txt"));
        assert!(multi.matches_path("bar"));
        assert!(!multi.matches_path("BAR"));
        assert!(!multi.matches_path("foo/bar"));

        // 4. Parent traversal pops only the traversed cwd components.
        let partial_pop = set(&[":(icase)../bar"], "fOo/BaR");
        assert!(partial_pop.matches_path("fOo/bar"));
        assert!(partial_pop.matches_path("fOo/BaR/file.txt"));
        assert!(!partial_pop.matches_path("foo/bar"));

        let full_pop = set(&[":(icase)../bar"], "fOo");
        assert!(full_pop.matches_path("bar"));
        assert!(full_pop.matches_path("BAR"));

        // 5. Wildcard body + literal cwd prefix.
        let wild = set(&[":(icase)b*"], "fOo");
        assert!(wild.matches_path("fOo/BAR2"));
        assert!(wild.matches_path("fOo/BaR/file.txt"));
        assert!(!wild.matches_path("foo/bar"));
        assert!(!wild.matches_path("FOO/bar"));

        let glob = set(&[":(icase,glob)*.txt"], "fOo");
        assert!(glob.matches_path("fOo/A.TXT"));
        assert!(!glob.matches_path("foo/A.TXT"));
        assert!(!glob.matches_path("fOo/sub/A.TXT"));

        // 6. :(top) and :(icase,top) match from repository root.
        let top_icase = set(&[":(icase,top)foo/bar"], "fOo");
        assert!(top_icase.matches_path("fOo/bar"));
        assert!(top_icase.matches_path("foo/BaR/file.txt"));
        assert!(top_icase.matches_path("FOO/bar/x"));

        // 7. Projection APIs carry the literal cwd boundary while keeping legacy getters usable.
        assert_eq!(
            sub_icase.positive_prefixes(),
            vec![PathBuf::from("fOo/bar")]
        );
        assert_eq!(sub_icase.plain_positive_prefixes(), None);
        let prefix_roots = sub_icase.positive_prefix_roots();
        assert_eq!(prefix_roots.len(), 1);
        let root = &prefix_roots[0];
        assert_eq!(root.path(), Path::new("fOo/bar"));
        assert!(root.icase());
        assert_eq!(root.literal_prefix_components(), 1);
        assert_eq!(root.literal_prefix(), PathBuf::from("fOo"));
        assert_eq!(root.safe_case_sensitive_root(), PathBuf::from("fOo"));
        assert!(root.matches_path("fOo/BaR/file.txt"));
        assert!(!root.matches_path("foo/BaR/file.txt"));
        assert!(root.matches_exact_path("fOo/BaR"));
        assert!(!root.matches_exact_path("fOo/BaR/file.txt"));
        assert!(!root.matches_exact_path("foo/BaR"));

        let wild_roots = wild.positive_depth_roots();
        assert!(wild.positive_prefix_roots().is_empty());
        assert_eq!(wild_roots.len(), 1);
        assert_eq!(wild_roots[0].path(), Path::new("fOo"));
        assert_eq!(wild_roots[0].literal_prefix(), PathBuf::from("fOo"));
        assert_eq!(
            wild_roots[0].safe_case_sensitive_root(),
            PathBuf::from("fOo")
        );

        let top_roots = top_icase.positive_depth_roots();
        assert_eq!(top_roots[0].literal_prefix_components(), 0);
        assert_eq!(top_roots[0].safe_case_sensitive_root(), PathBuf::new());

        // 8. Escaping the repository still fails closed with OutsideRepository.
        let workdir = Path::new("/repo");
        let cwd = workdir.join("fOo");
        let err = PathspecSet::from_workdir(&[":(icase)../../outside".to_string()], &cwd, workdir)
            .expect_err("pathspec escaping repository must fail");
        assert!(matches!(err, PathspecError::OutsideRepository { .. }));
    }

    #[test]
    fn is_path_outside_workdir_classifies_relative_absolute_and_magic_paths() {
        let workdir = Path::new("/tmp/ws/repo");
        let sub = workdir.join("sub");

        assert!(!is_path_outside_workdir("a.txt", workdir, workdir));
        assert!(!is_path_outside_workdir("sub/a.txt", workdir, workdir));
        assert!(!is_path_outside_workdir("../a.txt", &sub, workdir));
        assert!(is_path_outside_workdir("../out/o.txt", workdir, workdir));
        assert!(is_path_outside_workdir("../../out/o.txt", &sub, workdir));
        assert!(is_path_outside_workdir("/other/file.txt", workdir, workdir));
        assert!(!is_path_outside_workdir(
            "/tmp/ws/repo/sub/f.txt",
            workdir,
            workdir
        ));
        assert!(is_path_outside_workdir(
            "/tmp/ws/repo-other/f.txt",
            workdir,
            workdir
        ));
        // Pathspec magic tokens are never treated as literal outside paths.
        assert!(!is_path_outside_workdir(
            ":(exclude)../out/o.txt",
            workdir,
            workdir
        ));
        assert!(!is_path_outside_workdir(":/a.txt", workdir, workdir));
        assert!(!is_path_outside_workdir(":!a.txt", workdir, workdir));
        assert!(!is_path_outside_workdir(":^a.txt", workdir, workdir));
    }

    #[cfg(windows)]
    #[test]
    fn mixed_case_absolute_pathspec_stays_inside_and_preserves_suffix() {
        let workdir = Path::new(r"D:\Temp\repo");
        let raw = r"D:\TEMP\repo\Sub\A.TXT";
        assert!(!is_path_outside_workdir(raw, workdir, workdir));

        let specs = PathspecSet::from_workdir(&[raw.to_string()], workdir, workdir)
            .expect("mixed-case absolute pathspec must compile");
        assert!(specs.matches_path(Path::new("Sub/A.TXT")));
        assert!(!specs.matches_path(Path::new("sub/a.txt")));
    }

    #[test]
    fn parse_pathspec_file_forms() {
        // AC1: LF input.
        assert_eq!(
            parse_pathspec_file(b"fileA.t\nfileB.t\n", false).expect("LF"),
            vec!["fileA.t", "fileB.t"]
        );
        // AC2: CRLF input.
        assert_eq!(
            parse_pathspec_file(b"fileA.t\r\nfileB.t\r\n", false).expect("CRLF"),
            vec!["fileA.t", "fileB.t"]
        );
        // AC3: no trailing delimiter.
        assert_eq!(
            parse_pathspec_file(b"fileA.t\nfileB.t", false).expect("no trailing LF"),
            vec!["fileA.t", "fileB.t"]
        );
        // AC4: NUL mode with space and embedded newline.
        assert_eq!(
            parse_pathspec_file(b"file a.t\0file\nb.t\0", true).expect("NUL"),
            vec!["file a.t", "file\nb.t"]
        );
        // AC5: non-NUL multi-byte octal escapes `"\303\251.txt"` -> `é.txt`.
        let unquoted =
            parse_pathspec_file(b"\"\\303\\251.txt\"", false).expect("octal UTF-8 unquote");
        assert_eq!(unquoted, vec!["é.txt"]);
        assert_eq!(
            unquoted[0].as_bytes(),
            &[0xC3, 0xA9, 0x2E, 0x74, 0x78, 0x74]
        );
        // AC6: NUL mode keeps quoted input literal without unquoting.
        assert_eq!(
            parse_pathspec_file(b"\"\\303\\251.txt\"", true).expect("NUL literal"),
            vec!["\"\\303\\251.txt\""]
        );
        // AC7: non-NUL badly quoted line returns error containing `line is badly quoted`.
        let err = parse_pathspec_file(b"\"abc", false).expect_err("badly quoted must fail");
        assert!(
            err.to_string().contains("line is badly quoted"),
            "unexpected error: {err}"
        );
        // AC8: non-NUL escapes `\\`, `\"`, `\n`.
        let escaped =
            parse_pathspec_file(b"\"a\\\\b\\\"c\\nd\"", false).expect("backslash/quote/newline");
        assert_eq!(escaped, vec!["a\\b\"c\nd"]);
        assert_eq!(escaped[0].as_bytes(), b"a\\b\"c\nd");
    }

    #[test]
    fn attr_pathspec_magic_parses_and_evaluates_all_constraints() {
        let workdir = Path::new("/repo");
        let set = PathspecSet::from_workdir(
            &[
                ":(attr:files_named_a -binary !skip tag=v1\\,2)".to_string(),
                ":(exclude,attr:secret)".to_string(),
            ],
            workdir,
            workdir,
        )
        .expect("parse attr pathspec");
        assert!(set.has_attr_magic());
        assert!(!set.is_full_tree_match());
        assert!(set.plain_positive_prefixes().is_none());

        let eval = |path: &Path, attr: &str| -> AttributeState {
            match (path.to_str(), attr) {
                (Some("a/a"), "files_named_a") => AttributeState::Set,
                (Some("a/a"), "binary") => AttributeState::Unset,
                (Some("a/a"), "skip") => AttributeState::Unspecified,
                (Some("a/a"), "tag") => AttributeState::Value("v1,2".to_string()),
                (Some("a/secret"), "files_named_a") => AttributeState::Set,
                (Some("a/secret"), "binary") => AttributeState::Unset,
                (Some("a/secret"), "tag") => AttributeState::Value("v1,2".to_string()),
                (Some("a/secret"), "secret") => AttributeState::Set,
                (Some("a/wrong"), "files_named_a") => AttributeState::Set,
                (Some("a/wrong"), "binary") => AttributeState::Set,
                (Some("a/wrong"), "tag") => AttributeState::Value("v1,2".to_string()),
                _ => AttributeState::Unspecified,
            }
        };

        assert!(set.matches_path_with_attrs("a/a", eval));
        assert!(
            !set.matches_path_with_attrs("a/secret", eval),
            "exclude+attr must reject secret file"
        );
        assert!(
            !set.matches_path_with_attrs("a/wrong", eval),
            "-binary must reject file where binary is set"
        );
        assert!(!set.matches_path_with_attrs("b/b", eval));

        // Combined with path prefix and icase.
        let scoped = PathspecSet::from_workdir(
            &[":(top,icase,attr:keep)SUB/".to_string()],
            &workdir.join("nested"),
            workdir,
        )
        .expect("parse top+icase+attr");
        assert!(scoped.matches_path_with_attrs("sub/item.txt", |_, attr| {
            if attr == "keep" {
                AttributeState::Set
            } else {
                AttributeState::Unspecified
            }
        }));
        assert!(!scoped.matches_path_with_attrs("other/item.txt", |_, _| AttributeState::Set));

        // Invalid attr specs fail closed with InvalidPattern.
        for bad in [
            ":(attr:)",
            ":(attr:   )",
            ":(attr:-foo=bar)",
            ":(attr:!foo=bar)",
            ":(attr:bad$name)",
            ":(attr:val=trailing\\)",
        ] {
            let err = PathspecSet::from_workdir(&[bad.to_string()], workdir, workdir)
                .expect_err(&format!("{bad} must fail"));
            assert!(
                matches!(err, PathspecError::InvalidPattern { .. }),
                "expected InvalidPattern for {bad}, got {err:?}"
            );
        }
    }
}
