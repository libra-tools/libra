//! `--filter=<spec>` parsing and object-filter predicate evaluation for
//! `rev-list` (ADR-RL-08 / RL-12).
//!
//! Single source of truth for Git's `--filter` grammar (`blob:none`,
//! `blob:limit=<n>[kmg]`, `tree:<depth>`, `object:type=<commit|tag|tree|blob>`,
//! `combine:<a>+<b>`), repeatable intersection semantics, `--no-filter` resets,
//! and explicit unsupported classification for `sparse:oid=`.

use git_internal::internal::object::types::ObjectType;

use crate::utils::error::{CliError, CliResult, StableErrorCode};

const MAX_COMBINE_DEPTH: usize = 64;
const HINT_SPARSE_OID_UNSUPPORTED: &str =
    "use blob:none, blob:limit, tree:<depth> or object:type filters";

/// Parsed single `--filter=<spec>` expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ObjectFilterSpec {
    BlobNone,
    BlobLimit(u64),
    TreeDepth(usize),
    ObjectType(ObjectType),
    Combine(Vec<ObjectFilterSpec>),
}

/// Active intersection of zero or more `--filter=<spec>` expressions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ObjectFilter {
    specs: Vec<ObjectFilterSpec>,
}

impl ObjectFilter {
    pub(super) fn new(specs: Vec<ObjectFilterSpec>) -> Self {
        Self { specs }
    }

    pub(super) fn is_active(&self) -> bool {
        !self.specs.is_empty()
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

fn spec_min_tree_depth(spec: &ObjectFilterSpec) -> Option<usize> {
    match spec {
        ObjectFilterSpec::TreeDepth(depth) => Some(*depth),
        ObjectFilterSpec::Combine(parts) => parts.iter().filter_map(spec_min_tree_depth).min(),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::ObjectType(_) => None,
    }
}

fn spec_allows_commit(spec: &ObjectFilterSpec) -> bool {
    match spec {
        ObjectFilterSpec::ObjectType(kind) => *kind == ObjectType::Commit,
        ObjectFilterSpec::Combine(parts) => parts.iter().all(spec_allows_commit),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::TreeDepth(_) => true,
    }
}

fn spec_allows_tag(spec: &ObjectFilterSpec) -> bool {
    match spec {
        ObjectFilterSpec::ObjectType(kind) => *kind == ObjectType::Tag,
        ObjectFilterSpec::Combine(parts) => parts.iter().all(spec_allows_tag),
        ObjectFilterSpec::BlobNone
        | ObjectFilterSpec::BlobLimit(_)
        | ObjectFilterSpec::TreeDepth(_) => true,
    }
}

fn spec_allows_tree_at_depth(spec: &ObjectFilterSpec, depth: usize) -> bool {
    match spec {
        ObjectFilterSpec::TreeDepth(limit) => depth < *limit,
        ObjectFilterSpec::ObjectType(kind) => *kind == ObjectType::Tree,
        ObjectFilterSpec::Combine(parts) => parts
            .iter()
            .all(|part| spec_allows_tree_at_depth(part, depth)),
        ObjectFilterSpec::BlobNone | ObjectFilterSpec::BlobLimit(_) => true,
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
pub(super) fn parse_filter_spec(raw: &str) -> CliResult<ObjectFilterSpec> {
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
    if raw.starts_with("sparse:oid=") {
        return Err(CliError::failure(format!(
            "--filter={raw} is not supported by libra rev-list"
        ))
        .with_stable_code(StableErrorCode::Unsupported)
        .with_exit_code(128)
        .with_hint(HINT_SPARSE_OID_UNSUPPORTED));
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
