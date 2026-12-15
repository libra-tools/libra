//! `--filter=<spec>` parsing and object-filter predicate evaluation for
//! `rev-list` (ADR-RL-08 / RL-12).
//!
//! Single source of truth for Git's `--filter` grammar (`blob:none`,
//! `blob:limit=<n>[kmg]`, `tree:<depth>`, `object:type=<commit|tag|tree|blob>`,
//! `sparse:oid=<blob>`, `combine:<a>+<b>`), repeatable intersection semantics,
//! and `--no-filter` resets.

use git_internal::internal::object::types::ObjectType;

use crate::utils::error::{CliError, CliResult, StableErrorCode};

const MAX_COMBINE_DEPTH: usize = 64;

/// Parsed single `--filter=<spec>` expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObjectFilterSpec {
    BlobNone,
    BlobLimit(u64),
    TreeDepth(usize),
    ObjectType(ObjectType),
    SparseOid(String),
    Combine(Vec<ObjectFilterSpec>),
}

/// One compiled sparse-checkout / gitignore pattern line for
/// `--filter=sparse:oid=<blob>`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SparsePatternRule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    pattern: String,
}

/// Compiled sparse-checkout pattern list loaded from a `sparse:oid=<blob>`
/// object. Evaluates blob paths using Git's top-down directory-inheriting
/// last-match-wins semantics (`dir.c:path_matches_pattern_list`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompiledSparsePatterns {
    rules: Vec<SparsePatternRule>,
}

impl CompiledSparsePatterns {
    pub(super) fn parse(bytes: &[u8]) -> Self {
        let text = String::from_utf8_lossy(bytes);
        let mut rules = Vec::new();
        for raw_line in text.lines() {
            if let Some(rule) = parse_sparse_pattern_line(raw_line) {
                rules.push(rule);
            }
        }
        Self { rules }
    }

    /// Evaluate whether a blob at repo-relative `path` (forward-slash
    /// separated, no leading `/`) is included by this sparse pattern list.
    pub(super) fn allows_blob_path(&self, path: &str) -> bool {
        let path = path.trim_start_matches('/');
        if path.is_empty() {
            return false;
        }
        let mut decision: Option<bool> = None;
        // Walk ancestor directory prefixes top-down so directory rules (like
        // `sub/` or `!/*/`) propagate to descendants unless overridden.
        for (idx, byte) in path.bytes().enumerate() {
            if byte == b'/' {
                let dir_prefix = &path[..idx];
                if let Some(matched) = self.match_path(dir_prefix, true) {
                    decision = Some(matched);
                }
            }
        }
        if let Some(matched) = self.match_path(path, false) {
            decision = Some(matched);
        }
        decision.unwrap_or(false)
    }

    fn match_path(&self, path: &str, is_dir: bool) -> Option<bool> {
        let mut matched: Option<bool> = None;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            if sparse_rule_matches(rule, path) {
                matched = Some(!rule.negated);
            }
        }
        matched
    }
}

fn parse_sparse_pattern_line(raw: &str) -> Option<SparsePatternRule> {
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    // Strip unescaped trailing spaces.
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0usize;
        let mut pos = end - 1;
        while pos > 0 && bytes[pos - 1] == b'\\' {
            backslashes += 1;
            pos -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    let trimmed = &line[..end];
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let (negated, rest) = if let Some(after_bang) = trimmed.strip_prefix('!') {
        (true, after_bang)
    } else if let Some(escaped) = trimmed
        .strip_prefix("\\!")
        .or_else(|| trimmed.strip_prefix("\\#"))
    {
        // Leading escaped `!` or `#` is literal; retain the character itself.
        let prefix = &trimmed[1..2];
        let combined = format!("{prefix}{escaped}");
        return build_sparse_rule(false, &combined);
    } else {
        (false, trimmed)
    };

    build_sparse_rule(negated, rest)
}

fn build_sparse_rule(negated: bool, raw_pat: &str) -> Option<SparsePatternRule> {
    if raw_pat.is_empty() {
        return None;
    }
    let (dir_only, pat) = match raw_pat.strip_suffix('/') {
        Some(stripped) => (true, stripped),
        None => (false, raw_pat),
    };
    if pat.is_empty() {
        return None;
    }
    let (leading_slash, pat) = match pat.strip_prefix('/') {
        Some(stripped) => (true, stripped),
        None => (false, pat),
    };
    if pat.is_empty() {
        return None;
    }
    let anchored = leading_slash || pat.contains('/');
    Some(SparsePatternRule {
        negated,
        dir_only,
        anchored,
        pattern: pat.to_string(),
    })
}

fn sparse_rule_matches(rule: &SparsePatternRule, path: &str) -> bool {
    if rule.anchored {
        gitignore_wildmatch(&rule.pattern, path)
    } else {
        let basename = path.rsplit('/').next().unwrap_or(path);
        gitignore_wildmatch(&rule.pattern, basename)
    }
}

/// Pathname-aware glob matcher (`WM_PATHNAME` style) supporting `*` (non-`/`),
/// `?` (non-`/`), `[...]` character classes, `\` escapes, and `**` across
/// path segments (`**/`, `/**`, `/**/`).
fn gitignore_wildmatch(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn rec(
        p: &[char],
        t: &[char],
        pi: usize,
        ti: usize,
        memo: &mut Vec<Vec<Option<bool>>>,
    ) -> bool {
        if let Some(cached) = memo[pi][ti] {
            return cached;
        }
        let ans = if pi == p.len() {
            ti == t.len()
        } else if p[pi] == '*' && pi + 1 < p.len() && p[pi + 1] == '*' {
            // Collapse consecutive `*` runs.
            let mut next_pi = pi + 2;
            while next_pi < p.len() && p[next_pi] == '*' {
                next_pi += 1;
            }
            if next_pi < p.len() && p[next_pi] == '/' {
                // `**/` matches zero or more leading path segments.
                if rec(p, t, next_pi + 1, ti, memo) {
                    true
                } else {
                    // Advance past next `/` in `t`.
                    let mut k = ti;
                    let mut found = false;
                    while k < t.len() {
                        if t[k] == '/' && rec(p, t, next_pi + 1, k + 1, memo) {
                            found = true;
                            break;
                        }
                        k += 1;
                    }
                    found
                }
            } else if next_pi == p.len() {
                // Trailing `**` matches everything including `/`.
                true
            } else {
                // `**` followed by non-`/`: matches zero or more of any char.
                let mut k = ti;
                let mut found = false;
                loop {
                    if rec(p, t, next_pi, k, memo) {
                        found = true;
                        break;
                    }
                    if k == t.len() {
                        break;
                    }
                    k += 1;
                }
                found
            }
        } else if p[pi] == '*' {
            // Single `*` matches zero or more non-`/` characters.
            let mut k = ti;
            let mut found = false;
            loop {
                if rec(p, t, pi + 1, k, memo) {
                    found = true;
                    break;
                }
                if k == t.len() || t[k] == '/' {
                    break;
                }
                k += 1;
            }
            found
        } else if ti < t.len() && p[pi] == '?' {
            t[ti] != '/' && rec(p, t, pi + 1, ti + 1, memo)
        } else if p[pi] == '\\' {
            pi + 1 < p.len()
                && ti < t.len()
                && p[pi + 1] == t[ti]
                && rec(p, t, pi + 2, ti + 1, memo)
        } else if p[pi] == '[' {
            if ti < t.len() && t[ti] != '/' {
                if let Some((matched, next_pi)) = match_sparse_char_class(p, pi + 1, t[ti]) {
                    matched && rec(p, t, next_pi, ti + 1, memo)
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            ti < t.len() && p[pi] == t[ti] && rec(p, t, pi + 1, ti + 1, memo)
        };
        memo[pi][ti] = Some(ans);
        ans
    }
    let mut memo = vec![vec![None; t.len() + 1]; p.len() + 1];
    rec(&p, &t, 0, 0, &mut memo)
}

fn match_sparse_char_class(p: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut i = start;
    if i >= p.len() {
        return None;
    }
    let negated = if p[i] == '!' || p[i] == '^' {
        i += 1;
        true
    } else {
        false
    };
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        first = false;
        let item_start = if p[i] == '\\' {
            i += 1;
            let c = *p.get(i)?;
            i += 1;
            c
        } else {
            let c = p[i];
            i += 1;
            c
        };
        if i + 1 < p.len() && p[i] == '-' && p[i + 1] != ']' {
            i += 1;
            let item_end = if p[i] == '\\' {
                i += 1;
                let c = *p.get(i)?;
                i += 1;
                c
            } else {
                let c = p[i];
                i += 1;
                c
            };
            if item_start <= ch && ch <= item_end {
                matched = true;
            }
        } else if ch == item_start {
            matched = true;
        }
    }
    None
}

/// Active intersection of zero or more `--filter=<spec>` expressions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ObjectFilter {
    specs: Vec<ObjectFilterSpec>,
    sparse_matchers: Vec<CompiledSparsePatterns>,
}

impl ObjectFilter {
    pub(super) fn new(specs: Vec<ObjectFilterSpec>) -> Self {
        Self {
            specs,
            sparse_matchers: Vec::new(),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        !self.specs.is_empty()
    }

    /// Return all `sparse:oid=<spec>` targets referenced anywhere inside this
    /// filter (including inside `combine:...`) in declaration order.
    pub(super) fn sparse_oid_specs(&self) -> Vec<String> {
        let mut out = Vec::new();
        for spec in &self.specs {
            collect_sparse_oid_specs(spec, &mut out);
        }
        out
    }

    /// Attach compiled sparse pattern lists loaded for every `sparse:oid=`
    /// sub-filter.
    pub(super) fn set_sparse_matchers(&mut self, matchers: Vec<CompiledSparsePatterns>) {
        self.sparse_matchers = matchers;
    }

    /// Whether any `sparse:oid=` matcher is attached.
    pub(super) fn has_sparse_filter(&self) -> bool {
        !self.sparse_matchers.is_empty() || !self.sparse_oid_specs().is_empty()
    }

    /// Whether this filter only depends on object types (so a pack `.bitmap`
    /// type bitset can evaluate it without reading blobs or tree paths).
    pub(super) fn is_bitmap_compatible(&self) -> bool {
        self.specs.iter().all(spec_is_bitmap_compatible)
    }

    /// Whether a blob at `path` passes all active `sparse:oid=` filters.
    pub(super) fn allows_blob_sparse_path(&self, path: &str) -> bool {
        self.sparse_matchers
            .iter()
            .all(|matcher| matcher.allows_blob_path(path))
    }

    /// Return the tightest `tree:<depth>` limit across all active sub-filters,
    /// if any. Presence of a `tree:<depth>` filter changes tree deduplication
    /// to per-depth re-expansion (Git `list-objects-filter.c:161-241`).
    pub(super) fn min_tree_depth_limit(&self) -> Option<usize> {
        let mut min_limit: Option<usize> = None;
        for spec in &self.specs {
            if let Some(limit) = spec_min_tree_depth(spec) {
                min_limit = Some(min_limit.map_or(limit, |current| current.min(limit)));
            }
        }
        min_limit
    }

    /// Whether a non-exempt commit object should be emitted.
    pub(super) fn allows_commit(&self) -> bool {
        self.specs.iter().all(spec_allows_commit)
    }

    /// Whether a non-exempt tag object should be emitted.
    pub(super) fn allows_tag(&self) -> bool {
        self.specs.iter().all(spec_allows_tag)
    }

    /// Whether a non-exempt tree at `depth` (0 = commit root tree) should be
    /// emitted.
    pub(super) fn allows_tree_at_depth(&self, depth: usize) -> bool {
        self.specs
            .iter()
            .all(|spec| spec_allows_tree_at_depth(spec, depth))
    }

    /// Whether traversal should descend into a tree whose own entries lie at
    /// `child_depth` (i.e. `tree:<depth>` allows at least `child_depth < limit`).
    /// Note that `object:type=blob` does NOT prevent descending into trees.
    pub(super) fn should_descend_to_child_depth(&self, child_depth: usize) -> bool {
        match self.min_tree_depth_limit() {
            Some(limit) => child_depth < limit,
            None => true,
        }
    }

    /// If a blob at `depth` passes all cheap predicates (`blob:none`,
    /// `tree:<depth>`, `object:type=`) AND a `blob:limit=<n>` constraint is
    /// active, returns `Some(min_limit)`. Returns `None` when no storage size
    /// query is needed (either already rejected or unconditionally allowed).
    pub(super) fn blob_size_limit_if_otherwise_allowed(&self, depth: usize) -> Option<u64> {
        let mut size_limit: Option<u64> = None;
        for spec in &self.specs {
            match spec_blob_requirement(spec, depth) {
                BlobDecision::Reject => return None,
                BlobDecision::Accept => {}
                BlobDecision::AcceptIfSmallerThan(limit) => {
                    size_limit = Some(size_limit.map_or(limit, |cur| cur.min(limit)));
                }
            }
        }
        size_limit
    }

    /// Evaluate all non-size predicates for a blob at `depth`. Call when
    /// [`Self::blob_size_limit_if_otherwise_allowed`] returned `None`.
    pub(super) fn allows_blob_without_size_limit(&self, depth: usize) -> bool {
        self.specs
            .iter()
            .all(|spec| !matches!(spec_blob_requirement(spec, depth), BlobDecision::Reject))
    }

    /// Evaluate all blob predicates using a cached `decoded_object_size` result
    /// (`None` means missing object, kept for the downstream `--missing` probe).
    pub(super) fn allows_blob_with_known_size(&self, size: Option<u64>, depth: usize) -> bool {
        for spec in &self.specs {
            match spec_blob_requirement(spec, depth) {
                BlobDecision::Reject => return false,
                BlobDecision::Accept => {}
                BlobDecision::AcceptIfSmallerThan(limit) => {
                    if let Some(actual) = size
                        && actual >= limit
                    {
                        return false;
                    }
                }
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlobDecision {
    Accept,
    Reject,
    AcceptIfSmallerThan(u64),
}

fn collect_sparse_oid_specs(spec: &ObjectFilterSpec, out: &mut Vec<String>) {
    match spec {
        ObjectFilterSpec::SparseOid(oid_spec) => out.push(oid_spec.clone()),
        ObjectFilterSpec::Combine(parts) => {
            for part in parts {
                collect_sparse_oid_specs(part, out);
            }
        }
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::TreeDepth(_)
        | ObjectFilterSpec::ObjectType(_) => {}
    }
}

fn spec_is_bitmap_compatible(spec: &ObjectFilterSpec) -> bool {
    match spec {
        ObjectFilterSpec::BlobNone | ObjectFilterSpec::ObjectType(_) => true,
        ObjectFilterSpec::Combine(parts) => parts.iter().all(spec_is_bitmap_compatible),
        ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::TreeDepth(_)
        | ObjectFilterSpec::SparseOid(_) => false,
    }
}

fn spec_min_tree_depth(spec: &ObjectFilterSpec) -> Option<usize> {
    match spec {
        ObjectFilterSpec::TreeDepth(depth) => Some(*depth),
        ObjectFilterSpec::Combine(parts) => parts.iter().filter_map(spec_min_tree_depth).min(),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::ObjectType(_)
        | ObjectFilterSpec::SparseOid(_) => None,
    }
}

fn spec_allows_commit(spec: &ObjectFilterSpec) -> bool {
    match spec {
        ObjectFilterSpec::ObjectType(kind) => *kind == ObjectType::Commit,
        ObjectFilterSpec::Combine(parts) => parts.iter().all(spec_allows_commit),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::TreeDepth(_)
        | ObjectFilterSpec::SparseOid(_) => true,
    }
}

fn spec_allows_tag(spec: &ObjectFilterSpec) -> bool {
    match spec {
        ObjectFilterSpec::ObjectType(kind) => *kind == ObjectType::Tag,
        ObjectFilterSpec::Combine(parts) => parts.iter().all(spec_allows_tag),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::TreeDepth(_)
        | ObjectFilterSpec::SparseOid(_) => true,
    }
}

fn spec_allows_tree_at_depth(spec: &ObjectFilterSpec, depth: usize) -> bool {
    match spec {
        ObjectFilterSpec::TreeDepth(limit) => depth < *limit,
        ObjectFilterSpec::ObjectType(kind) => *kind == ObjectType::Tree,
        ObjectFilterSpec::Combine(parts) => parts
            .iter()
            .all(|part| spec_allows_tree_at_depth(part, depth)),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::SparseOid(_) => true,
    }
}

fn spec_blob_requirement(spec: &ObjectFilterSpec, depth: usize) -> BlobDecision {
    match spec {
        ObjectFilterSpec::BlobNone => BlobDecision::Reject,
        ObjectFilterSpec::BlobLimit(limit) => BlobDecision::AcceptIfSmallerThan(*limit),
        ObjectFilterSpec::TreeDepth(limit) => {
            if depth < *limit {
                BlobDecision::Accept
            } else {
                BlobDecision::Reject
            }
        }
        ObjectFilterSpec::ObjectType(kind) => {
            if *kind == ObjectType::Blob {
                BlobDecision::Accept
            } else {
                BlobDecision::Reject
            }
        }
        ObjectFilterSpec::SparseOid(_) => BlobDecision::Accept,
        ObjectFilterSpec::Combine(parts) => {
            let mut min_limit: Option<u64> = None;
            for part in parts {
                match spec_blob_requirement(part, depth) {
                    BlobDecision::Reject => return BlobDecision::Reject,
                    BlobDecision::Accept => {}
                    BlobDecision::AcceptIfSmallerThan(limit) => {
                        min_limit = Some(min_limit.map_or(limit, |cur| cur.min(limit)));
                    }
                }
            }
            match min_limit {
                Some(limit) => BlobDecision::AcceptIfSmallerThan(limit),
                None => BlobDecision::Accept,
            }
        }
    }
}

fn invalid_filter_spec(raw: &str) -> CliError {
    CliError::fatal(format!("invalid filter-spec '{raw}'"))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129)
}

/// Parse one `--filter=<spec>` string using Git's exact validation rules and
/// diagnostics (ADR-RL-08 / RL-12).
pub(crate) fn parse_filter_spec(raw: &str) -> CliResult<ObjectFilterSpec> {
    parse_filter_spec_bounded(raw, 0)
}

fn parse_filter_spec_bounded(raw: &str, depth: usize) -> CliResult<ObjectFilterSpec> {
    if depth > MAX_COMBINE_DEPTH {
        return Err(invalid_filter_spec(raw));
    }
    if raw == "blob:none" {
        return Ok(ObjectFilterSpec::BlobNone);
    }
    if let Some(limit_str) = raw.strip_prefix("blob:limit=") {
        let limit = parse_blob_limit(limit_str).ok_or_else(|| invalid_filter_spec(raw))?;
        return Ok(ObjectFilterSpec::BlobLimit(limit));
    }
    if let Some(depth_str) = raw.strip_prefix("tree:") {
        let tree_depth = parse_tree_depth(depth_str).ok_or_else(|| {
            CliError::fatal("expected 'tree:<depth>'")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129)
        })?;
        return Ok(ObjectFilterSpec::TreeDepth(tree_depth));
    }
    if let Some(type_str) = raw.strip_prefix("object:type=") {
        let obj_type = match type_str {
            "commit" => ObjectType::Commit,
            "tag" => ObjectType::Tag,
            "tree" => ObjectType::Tree,
            "blob" => ObjectType::Blob,
            other => {
                return Err(CliError::fatal(format!(
                    "'{other}' for 'object:type=<type>' is not a valid object type"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129));
            }
        };
        return Ok(ObjectFilterSpec::ObjectType(obj_type));
    }
    if let Some(rest) = raw.strip_prefix("combine:") {
        if rest.is_empty() {
            return Err(CliError::fatal("expected something after combine:")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129));
        }
        let mut sub_specs = Vec::new();
        for encoded_part in rest.split('+') {
            let decoded =
                url_percent_decode(encoded_part).ok_or_else(|| invalid_filter_spec(raw))?;
            sub_specs.push(parse_filter_spec_bounded(&decoded, depth + 1)?);
        }
        return Ok(ObjectFilterSpec::Combine(sub_specs));
    }
    if raw.starts_with("sparse:path=") {
        return Err(
            CliError::fatal("sparse:path filters support has been dropped")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129),
        );
    }
    if let Some(oid_spec) = raw.strip_prefix("sparse:oid=") {
        if oid_spec.is_empty() {
            return Err(invalid_filter_spec(raw));
        }
        return Ok(ObjectFilterSpec::SparseOid(oid_spec.to_string()));
    }

    Err(invalid_filter_spec(raw))
}

/// Parse `<n>[kmg]` (case-insensitive unit suffix) as an unsigned 64-bit byte
/// limit with checked multiplication (overflow rejected, never wraps).
fn parse_blob_limit(raw: &str) -> Option<u64> {
    if raw.is_empty() {
        return None;
    }
    let (digits, multiplier) = match raw.as_bytes().last().copied()? {
        b'k' | b'K' => (&raw[..raw.len() - 1], 1024u64),
        b'm' | b'M' => (&raw[..raw.len() - 1], 1024u64 * 1024),
        b'g' | b'G' => (&raw[..raw.len() - 1], 1024u64 * 1024 * 1024),
        _ => (raw, 1u64),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<u64>().ok()?;
    value.checked_mul(multiplier)
}

fn parse_tree_depth(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn url_percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Build the effective [`ObjectFilter`] from ordered `--filter` / `--no-filter`
/// events, validating every `--filter` spec in argv order and rejecting an
/// active filter without `--objects` (GC-RL-02 / ADR-RL-08 / RL-12).
pub(super) fn resolve_object_filter(
    filter_ops: &[Option<&str>],
    want_objects: bool,
) -> CliResult<ObjectFilter> {
    let mut specs = Vec::new();
    for op in filter_ops {
        match op {
            Some(raw) => specs.push(parse_filter_spec(raw)?),
            None => specs.clear(),
        }
    }
    let filter = ObjectFilter::new(specs);
    if filter.is_active() && !want_objects {
        return Err(CliError::fatal("object filtering requires --objects")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129));
    }
    Ok(filter)
}
