//! Default merge-message rendering, including the `merge.log` shortlog block.

use std::collections::{HashSet, VecDeque};

use git_internal::{
    hash::ObjectHash,
    internal::object::{commit::Commit, tag::Tag, types::ObjectType},
};

use crate::{
    command::{load_object, load_object_raw},
    common_utils::parse_commit_msg,
    internal::{
        config::{LocalIdentityTarget, read_cascaded_config_values_strict},
        tag::tag_message_without_signature,
    },
    utils::{
        error::{CliError, StableErrorCode},
        util,
    },
};

/// Maximum depth when peeling nested annotated tag objects to a target commit.
pub(crate) const MAX_ANNOTATED_TAG_PEEL_DEPTH: usize = 16;

/// Result of peeling a commit or annotated tag OID to its underlying commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeeledCommitTarget {
    pub(crate) commit_oid: ObjectHash,
    /// Outermost non-empty annotated tag message body (PGP/SSH signature block
    /// stripped and leading/trailing blank lines normalized), or `None` for
    /// direct commits / lightweight tags / empty tag messages.
    pub(crate) tag_message: Option<String>,
}

/// Errors returned when peeling a commit or annotated tag target.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PeelTagError {
    #[error("failed to access object store: {0}")]
    Storage(String),
    #[error("failed to load object {oid}: {detail}")]
    ObjectLoad { oid: ObjectHash, detail: String },
    #[error("object {oid} is a {kind:?}, not a commit")]
    NonCommitTarget { oid: ObjectHash, kind: ObjectType },
    #[error("annotated tag nesting exceeded depth limit at {oid}")]
    DepthLimitExceeded { oid: ObjectHash },
}

/// Normalize an annotated tag message by stripping any appended PGP/SSH/X.509
/// signature block (and any leading `gpgsig` header) and trimming surrounding
/// whitespace/blank lines. Returns `None` if nothing remains.
pub(crate) fn extract_annotated_tag_message(raw_message: &str) -> Option<String> {
    let unsigned = tag_message_without_signature(raw_message);
    let (body, _) = parse_commit_msg(unsigned);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Peel `raw_oid` through up to [`MAX_ANNOTATED_TAG_PEEL_DEPTH`] annotated
/// `Tag` objects to the underlying `Commit` OID, capturing the outermost
/// non-empty tag message body. Rejects non-commit targets (blob/tree) cleanly.
pub(crate) fn peel_to_commit_with_tag_message(
    raw_oid: ObjectHash,
) -> Result<PeeledCommitTarget, PeelTagError> {
    let storage =
        util::try_objects_storage().map_err(|error| PeelTagError::Storage(error.to_string()))?;
    let mut current_oid = raw_oid;
    let mut tag_message: Option<String> = None;
    for depth in 0..=MAX_ANNOTATED_TAG_PEEL_DEPTH {
        let obj_type =
            storage
                .get_object_type(&current_oid)
                .map_err(|error| PeelTagError::ObjectLoad {
                    oid: current_oid,
                    detail: error.to_string(),
                })?;
        match obj_type {
            ObjectType::Commit => {
                return Ok(PeeledCommitTarget {
                    commit_oid: current_oid,
                    tag_message,
                });
            }
            ObjectType::Tag => {
                if depth == MAX_ANNOTATED_TAG_PEEL_DEPTH {
                    return Err(PeelTagError::DepthLimitExceeded { oid: raw_oid });
                }
                let tag_obj: Tag =
                    load_object_raw(&current_oid).map_err(|error| PeelTagError::ObjectLoad {
                        oid: current_oid,
                        detail: error.to_string(),
                    })?;
                if tag_message.is_none() {
                    tag_message = extract_annotated_tag_message(&tag_obj.message);
                }
                current_oid = tag_obj.object_hash;
            }
            kind => {
                return Err(PeelTagError::NonCommitTarget {
                    oid: current_oid,
                    kind,
                });
            }
        }
    }
    Err(PeelTagError::DepthLimitExceeded { oid: raw_oid })
}

/// Validate a `--into-name` destination value shared by `merge` and
/// `fmt-merge-msg`. Rejects empty, whitespace-only, or control-character
/// strings (including NUL, CR, LF).
pub(crate) fn validate_into_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("option '--into-name' requires a non-empty destination name".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("option '--into-name' must not contain control characters".to_string());
    }
    Ok(())
}

/// Maximum byte length accepted for a single `merge.suppressDest` glob pattern.
pub(crate) const MAX_SUPPRESS_DEST_PATTERN_BYTES: usize = 4096;

/// Maximum byte length accepted for a destination branch name matched against
/// `merge.suppressDest`.
pub(crate) const MAX_SUPPRESS_DEST_VALUE_BYTES: usize = 4096;

/// Evaluate Git's multi-valued `merge.suppressDest` configuration across
/// system → global → local → CLI `-c` layers to decide whether `into <dest>`
/// should be omitted from default merge subjects.
pub(crate) async fn should_suppress_destination(destination: &str) -> Result<bool, String> {
    let values =
        read_cascaded_config_values_strict(LocalIdentityTarget::CurrentRepo, "merge.suppressDest")
            .await
            .map_err(|error| format!("{error:#}"))?;
    should_suppress_destination_from_values(destination, &values)
}

/// Pure evaluation helper for `merge.suppressDest` values:
/// - unset (no entries): suppress `"main"` and `"master"` by default
/// - empty entry `""`: clears all previously accumulated patterns (including
///   the default suppression when no non-empty entry follows)
/// - subsequent non-empty entries: append glob patterns matched via
///   [`glob_matches`] (Git `WM_PATHNAME` wildmatch semantics).
pub(crate) fn should_suppress_destination_from_values(
    destination: &str,
    values: &[String],
) -> Result<bool, String> {
    if values.is_empty() {
        return Ok(matches!(destination, "main" | "master"));
    }
    let mut patterns: Vec<&str> = Vec::new();
    for value in values {
        if value.is_empty() {
            patterns.clear();
        } else {
            patterns.push(value.as_str());
        }
    }
    if patterns.is_empty() {
        return Ok(false);
    }
    for pattern in &patterns {
        if pattern.len() > MAX_SUPPRESS_DEST_PATTERN_BYTES {
            return Err(format!(
                "merge.suppressDest pattern length ({} bytes) exceeds maximum supported length ({MAX_SUPPRESS_DEST_PATTERN_BYTES} bytes); shorten the configured pattern",
                pattern.len()
            ));
        }
    }
    if destination.len() > MAX_SUPPRESS_DEST_VALUE_BYTES {
        return Err(format!(
            "merge destination length ({} bytes) exceeds maximum supported length ({MAX_SUPPRESS_DEST_VALUE_BYTES} bytes); use a shorter branch or --into-name value",
            destination.len()
        ));
    }
    for pattern in patterns {
        if glob_matches(pattern, destination)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Match `value` against `pattern` using Git `wildmatch` with `WM_PATHNAME`
/// semantics (`*`, `?`, `[...]`/`[!...]`/`[^...]` do not cross `/`; `**` at
/// path-component boundaries crosses `/`; `\x` escapes literals).
///
/// Uses an iterative two-row NFA/DP evaluation with O(|pattern| + |value|)
/// space and zero recursion, rejecting inputs beyond
/// [`MAX_SUPPRESS_DEST_PATTERN_BYTES`] / [`MAX_SUPPRESS_DEST_VALUE_BYTES`].
pub(crate) fn glob_matches(pattern: &str, value: &str) -> Result<bool, String> {
    if pattern.len() > MAX_SUPPRESS_DEST_PATTERN_BYTES {
        return Err(format!(
            "merge.suppressDest pattern length ({} bytes) exceeds maximum supported length ({MAX_SUPPRESS_DEST_PATTERN_BYTES} bytes); shorten the configured pattern",
            pattern.len()
        ));
    }
    if value.len() > MAX_SUPPRESS_DEST_VALUE_BYTES {
        return Err(format!(
            "merge destination length ({} bytes) exceeds maximum supported length ({MAX_SUPPRESS_DEST_VALUE_BYTES} bytes); use a shorter branch or --into-name value",
            value.len()
        ));
    }

    #[derive(Clone, Copy)]
    enum GlobToken {
        DoubleStarEnd,
        DoubleStarDir,
        Star,
        Question,
        Literal(u8),
        CharClass { start: usize },
    }

    fn parse_char_class_end(pat: &[u8], start: usize) -> Option<usize> {
        if start >= pat.len() {
            return None;
        }
        let mut idx = start;
        if matches!(pat.get(idx), Some(b'!' | b'^')) {
            idx += 1;
        }
        let mut first = true;
        while idx < pat.len() {
            let b = pat[idx];
            if b == b']' && !first {
                return Some(idx + 1);
            }
            first = false;
            if b == b'\\' {
                idx += 1;
                pat.get(idx)?;
            }
            idx += 1;
            if idx + 1 < pat.len() && pat[idx] == b'-' && pat[idx + 1] != b']' {
                idx += 1;
                if pat[idx] == b'\\' {
                    idx += 1;
                    pat.get(idx)?;
                }
                idx += 1;
            }
        }
        None
    }

    fn match_char_class(pat: &[u8], start: usize, ch: u8) -> Option<bool> {
        // `start` points to the byte immediately after `[`.
        if start >= pat.len() {
            return None;
        }
        let mut idx = start;
        let negated = matches!(pat.get(idx), Some(b'!' | b'^'));
        if negated {
            idx += 1;
        }
        let mut matched = false;
        let mut first = true;
        while idx < pat.len() {
            let b = pat[idx];
            if b == b']' && !first {
                return Some(if negated { !matched } else { matched });
            }
            first = false;
            let c1 = if b == b'\\' {
                idx += 1;
                *pat.get(idx)?
            } else {
                b
            };
            idx += 1;
            if idx + 1 < pat.len() && pat[idx] == b'-' && pat[idx + 1] != b']' {
                idx += 1;
                let c2 = if pat[idx] == b'\\' {
                    idx += 1;
                    *pat.get(idx)?
                } else {
                    pat[idx]
                };
                idx += 1;
                if c1 <= ch && ch <= c2 {
                    matched = true;
                }
            } else if ch == c1 {
                matched = true;
            }
        }
        None
    }

    let pat = pattern.as_bytes();
    let val = value.as_bytes();

    // Linearly tokenize the pattern; any unclosed `[` or trailing lone `\`
    // makes a full-pattern match impossible (matching prior DP behavior).
    let mut tokens = Vec::with_capacity(pat.len());
    let mut pi = 0usize;
    let mut at_slash_boundary = true;
    while pi < pat.len() {
        if at_slash_boundary && pat.get(pi) == Some(&b'*') && pat.get(pi + 1) == Some(&b'*') {
            let after = pi + 2;
            if after == pat.len() {
                tokens.push(GlobToken::DoubleStarEnd);
                pi = after;
                at_slash_boundary = false;
                continue;
            } else if pat.get(after) == Some(&b'/') {
                tokens.push(GlobToken::DoubleStarDir);
                pi = after + 1;
                at_slash_boundary = true;
                continue;
            }
        }
        match pat[pi] {
            b'*' => {
                // Coalesce consecutive `*` tokens inside a single segment.
                if !matches!(tokens.last(), Some(GlobToken::Star)) {
                    tokens.push(GlobToken::Star);
                }
                pi += 1;
                at_slash_boundary = false;
            }
            b'?' => {
                tokens.push(GlobToken::Question);
                pi += 1;
                at_slash_boundary = false;
            }
            b'\\' => {
                let Some(&escaped) = pat.get(pi + 1) else {
                    return Ok(false);
                };
                tokens.push(GlobToken::Literal(escaped));
                pi += 2;
                at_slash_boundary = false;
            }
            b'[' => {
                let Some(next_pi) = parse_char_class_end(pat, pi + 1) else {
                    return Ok(false);
                };
                tokens.push(GlobToken::CharClass { start: pi + 1 });
                pi = next_pi;
                at_slash_boundary = false;
            }
            literal => {
                tokens.push(GlobToken::Literal(literal));
                pi += 1;
                at_slash_boundary = literal == b'/';
            }
        }
    }

    let n = val.len();
    let mut curr = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    curr[0] = true;

    for token in tokens {
        next.fill(false);
        match token {
            GlobToken::DoubleStarEnd => {
                return Ok(curr.iter().any(|&reachable| reachable));
            }
            GlobToken::DoubleStarDir => {
                let mut seen_reachable = false;
                for vi in 0..=n {
                    if curr[vi] {
                        seen_reachable = true;
                        next[vi] = true;
                    }
                    if seen_reachable && vi < n && val[vi] == b'/' {
                        next[vi + 1] = true;
                    }
                }
            }
            GlobToken::Star => {
                let mut run_active = false;
                for vi in 0..=n {
                    if curr[vi] {
                        run_active = true;
                    }
                    if run_active {
                        next[vi] = true;
                    }
                    if vi < n && val[vi] == b'/' {
                        run_active = false;
                    }
                }
            }
            GlobToken::Question => {
                for vi in 0..n {
                    if curr[vi] && val[vi] != b'/' {
                        next[vi + 1] = true;
                    }
                }
            }
            GlobToken::Literal(literal) => {
                for vi in 0..n {
                    if curr[vi] && val[vi] == literal {
                        next[vi + 1] = true;
                    }
                }
            }
            GlobToken::CharClass { start } => {
                for vi in 0..n {
                    if curr[vi]
                        && val[vi] != b'/'
                        && match_char_class(pat, start, val[vi]) == Some(true)
                    {
                        next[vi + 1] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut curr, &mut next);
        if !curr.iter().any(|&reachable| reachable) {
            return Ok(false);
        }
    }

    Ok(curr[n])
}

/// Hard upper bound on unique target-side commits scanned while counting and
/// collecting shortlog entries (ADR-I977-02).
pub(crate) const MAX_SIDE_COMMITS_SCAN: usize = 100_000;

/// Fixed actionable hint attached to `LBR-MERGE-001` (`MergeShortlogScanLimitExceeded`).
pub(crate) const SHORTLOG_SCAN_LIMIT_HINT: &str = "reduce the merge range and retry";

/// Result of walking unique target-side commits for the merge shortlog block
/// (ADR-I977-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SideSubjects {
    /// At most `limit` commit subjects in BFS order starting from the target tip.
    pub(crate) subjects: Vec<String>,
    /// Exact count of unique target-side commits (not in the excluded set).
    pub(crate) total: usize,
}

/// Result of a single target-side revwalk collecting both shortlog subjects and
/// author/committer attribution counts for `fmt-merge-msg` (ADR-I975-01/04).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SideSubjectsWithStats {
    pub(crate) side: SideSubjects,
    /// `(author_name, commit_count)` sorted by count descending, then name ascending.
    pub(crate) authors: Vec<(String, usize)>,
    /// `(committer_name, commit_count)` for committers distinct from `current_user`
    /// and from the commit's author, sorted by count descending, then name ascending.
    pub(crate) committers: Vec<(String, usize)>,
}

/// Construct the stable `LBR-MERGE-001` error returned when the target-side
/// shortlog scan exceeds [`MAX_SIDE_COMMITS_SCAN`].
pub(crate) fn shortlog_scan_limit_error() -> CliError {
    CliError::fatal(format!(
        "merge shortlog scan exceeded maximum commit limit ({MAX_SIDE_COMMITS_SCAN})"
    ))
    .with_stable_code(StableErrorCode::MergeShortlogScanLimitExceeded)
    .with_exit_code(128)
    .with_hint(SHORTLOG_SCAN_LIMIT_HINT)
}

/// Classification of a merge target determined once at ref resolution time
/// (ADR-I974-01). Shared by title decoration and shortlog section rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeTargetKind {
    Branch,
    Tag,
    RemoteTracking { remote: String },
    Commit,
}

/// Resolved merge target metadata threaded from `resolve_merge_target` to
/// message generation (ADR-I974-01 / ADR-I974-04).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergeTarget {
    pub(crate) kind: MergeTargetKind,
    /// Name rendered inside `decorated_label` (`branch 'x'`, `tag 'x'`,
    /// `remote-tracking branch 'o/x'`, or `commit '<full-oid>'`).
    pub(crate) name: String,
    /// Literal user argument rendered inside `section_label` for commit targets
    /// (e.g. `c2^{commit}`), or the short ref name for named refs.
    pub(crate) literal: String,
    /// Peeled target commit OID.
    pub(crate) oid: ObjectHash,
    /// Annotated tag message body when the target is an annotated tag.
    pub(crate) tag_message: Option<String>,
}

/// Render the decorated target label used in merge commit subjects (ADR-I974-01).
pub(crate) fn decorated_label(kind: &MergeTargetKind, name: &str) -> String {
    match kind {
        MergeTargetKind::Branch => format!("branch '{name}'"),
        MergeTargetKind::Tag => format!("tag '{name}'"),
        MergeTargetKind::RemoteTracking { .. } => format!("remote-tracking branch '{name}'"),
        MergeTargetKind::Commit => format!("commit '{name}'"),
    }
}

/// Render the shortlog section header label used in `merge --log` (ADR-I974-04):
/// branches are unprefixed (`* side:`), tags use `tag '<name>'`, remote-tracking
/// branches use `remote-tracking branch '<o/x>'`, and commits preserve the
/// literal user argument (`commit '<literal>'`).
pub(crate) fn section_label(kind: &MergeTargetKind, literal: &str) -> String {
    match kind {
        MergeTargetKind::Branch => literal.to_string(),
        MergeTargetKind::Tag => format!("tag '{literal}'"),
        MergeTargetKind::RemoteTracking { .. } => format!("remote-tracking branch '{literal}'"),
        MergeTargetKind::Commit => format!("commit '{literal}'"),
    }
}

/// Format the default merge subject line without shortlog or tag body.
pub(crate) fn format_default_subject(
    kind: &MergeTargetKind,
    name: &str,
    into_destination: Option<&str>,
) -> String {
    let label = decorated_label(kind, name);
    match into_destination {
        Some(destination) => format!("Merge {label} into {destination}"),
        None => format!("Merge {label}"),
    }
}

pub(crate) fn default_message(
    current: ObjectHash,
    target: &MergeTarget,
    into_destination: Option<&str>,
    log_limit: usize,
) -> Result<String, String> {
    let mut message = format_default_subject(&target.kind, &target.name, into_destination);
    if log_limit == 0 {
        if let Some(tag_msg) = target
            .tag_message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            message.push_str("\n\n");
            message.push_str(tag_msg);
        }
        return Ok(message);
    }
    append_shortlog(message, current, target, log_limit)
}

/// Append the Git-style target-side shortlog (and annotated tag body when
/// present) to an already-resolved message. This is used when an explicit CLI
/// `-m` is combined with `--log` or by [`default_message`]; config-only
/// `merge.log` is suppressed by the caller for explicit messages.
pub(crate) fn append_shortlog(
    message: String,
    current: ObjectHash,
    target: &MergeTarget,
    log_limit: usize,
) -> Result<String, String> {
    if log_limit == 0 {
        return Ok(message);
    }

    let excluded = reachable_ids(current)?;
    let side =
        unique_side_subjects(target.oid, &excluded, log_limit).map_err(|err| err.to_string())?;
    let header = section_label(&target.kind, &target.literal);
    Ok(render_shortlog(
        message,
        &header,
        target.tag_message.as_deref(),
        &side,
    ))
}

fn render_shortlog(
    mut message: String,
    section_header: &str,
    tag_message: Option<&str>,
    side: &SideSubjects,
) -> String {
    if let Some(tag_msg) = tag_message.map(str::trim).filter(|m| !m.is_empty()) {
        message.push_str("\n\n");
        message.push_str(tag_msg);
    }
    if side.total == 0 || side.subjects.is_empty() {
        return message;
    }
    let truncated = side.total > side.subjects.len();
    if truncated {
        message.push_str(&format!("\n\n* {section_header}: ({} commits)", side.total));
    } else {
        message.push_str(&format!("\n\n* {section_header}:"));
    }
    for subject in &side.subjects {
        message.push_str("\n  ");
        message.push_str(subject);
    }
    if truncated {
        message.push_str("\n  ...");
    }
    message
}

fn reachable_ids(start: ObjectHash) -> Result<HashSet<ObjectHash>, String> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([start]);
    while let Some(commit_id) = queue.pop_front() {
        if !seen.insert(commit_id) {
            continue;
        }
        let commit = load_commit(commit_id)?;
        queue.extend(commit.parent_commit_ids);
    }
    Ok(seen)
}

fn unique_side_subjects(
    start: ObjectHash,
    excluded: &HashSet<ObjectHash>,
    limit: usize,
) -> Result<SideSubjects, CliError> {
    unique_side_subjects_with(start, excluded, limit, MAX_SIDE_COMMITS_SCAN, load_commit)
}

fn unique_side_subjects_with<F>(
    start: ObjectHash,
    excluded: &HashSet<ObjectHash>,
    limit: usize,
    max_scan: usize,
    mut load: F,
) -> Result<SideSubjects, CliError>
where
    F: FnMut(ObjectHash) -> Result<Commit, String>,
{
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([start]);
    let mut subjects = Vec::with_capacity(limit.min(64));
    let mut total = 0usize;
    while let Some(commit_id) = queue.pop_front() {
        if excluded.contains(&commit_id) || !seen.insert(commit_id) {
            continue;
        }
        if total >= max_scan {
            tracing::warn!(
                max_scan,
                "merge shortlog commit scan exceeded limit; refusing to synthesize truncated count"
            );
            return Err(shortlog_scan_limit_error());
        }
        let commit = load(commit_id)
            .map_err(|msg| CliError::fatal(msg).with_stable_code(StableErrorCode::RepoCorrupt))?;
        total += 1;
        if subjects.len() < limit {
            let subject = parse_commit_msg(&commit.message)
                .0
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            subjects.push(subject);
        }
        for parent in commit.parent_commit_ids {
            if !excluded.contains(&parent) && !seen.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }
    Ok(SideSubjects { subjects, total })
}

/// Single-pass revwalk shared by `fmt-merge-msg` to collect both shortlog
/// subjects and author/committer attribution statistics without a second walk
/// (ADR-I975-01 / ADR-I975-04).
pub(crate) fn collect_side_subjects_with_stats(
    current: Option<ObjectHash>,
    target_oid: ObjectHash,
    limit: usize,
    current_user: Option<&str>,
) -> Result<SideSubjectsWithStats, String> {
    let excluded = match current {
        Some(head_oid) => reachable_ids(head_oid)?,
        None => HashSet::new(),
    };
    collect_side_subjects_with_stats_loader(
        target_oid,
        &excluded,
        limit,
        MAX_SIDE_COMMITS_SCAN,
        current_user,
        load_commit,
    )
    .map_err(|err| err.to_string())
}

/// Format the `fmt-merge-msg` shortlog section reusing [`render_shortlog`]
/// with optional annotated tag body folded BEFORE `# By ...` / `# Via ...`
/// attribution lines and the `* <header>:` bullet (ADR-I975-04 / MP2-02).
pub(crate) fn render_fmt_merge_msg_shortlog(
    mut message: String,
    section_header: &str,
    tag_message: Option<&str>,
    side_with_stats: &SideSubjectsWithStats,
    current_user: Option<&str>,
    comment_char: &str,
) -> String {
    if let Some(tag_msg) = tag_message.map(str::trim).filter(|m| !m.is_empty()) {
        message.push_str("\n\n");
        message.push_str(tag_msg);
    }
    if side_with_stats.side.total == 0 || side_with_stats.side.subjects.is_empty() {
        return message;
    }

    let mut stat_lines: Vec<String> = Vec::new();
    let me = current_user.unwrap_or_default();

    let authors = &side_with_stats.authors;
    if !authors.is_empty() && !(authors.len() == 1 && authors[0].0 == me) {
        let by_line = match authors.len() {
            1 => format!("{comment_char} By {}", authors[0].0),
            2 => format!(
                "{comment_char} By {} ({}) and {} ({})",
                authors[0].0, authors[0].1, authors[1].0, authors[1].1
            ),
            _ => format!(
                "{comment_char} By {} ({}) and others",
                authors[0].0, authors[0].1
            ),
        };
        stat_lines.push(by_line);
    }

    let committers = &side_with_stats.committers;
    if !committers.is_empty() {
        let via_line = match committers.len() {
            1 => format!("{comment_char} Via {}", committers[0].0),
            2 => format!(
                "{comment_char} Via {} ({}) and {} ({})",
                committers[0].0, committers[0].1, committers[1].0, committers[1].1
            ),
            _ => format!(
                "{comment_char} Via {} ({}) and others",
                committers[0].0, committers[0].1
            ),
        };
        stat_lines.push(via_line);
    }

    if stat_lines.is_empty() {
        return render_shortlog(message, section_header, None, &side_with_stats.side);
    }

    message.push_str("\n\n");
    for (idx, line) in stat_lines.iter().enumerate() {
        if idx > 0 {
            message.push('\n');
        }
        message.push_str(line);
    }
    let shortlog_only = render_shortlog(String::new(), section_header, None, &side_with_stats.side);
    // `render_shortlog` starts with `\n\n* ...`; replace the double newline with
    // a single newline so the `* <header>:` line immediately follows the stats.
    message.push('\n');
    message.push_str(shortlog_only.trim_start_matches('\n'));
    message
}

fn collect_side_subjects_with_stats_loader<F>(
    start: ObjectHash,
    excluded: &HashSet<ObjectHash>,
    limit: usize,
    max_scan: usize,
    current_user: Option<&str>,
    mut load: F,
) -> Result<SideSubjectsWithStats, CliError>
where
    F: FnMut(ObjectHash) -> Result<Commit, String>,
{
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([start]);
    let mut subjects = Vec::with_capacity(limit.min(64));
    let mut total = 0usize;
    let mut author_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut committer_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let me = current_user.unwrap_or_default();

    while let Some(commit_id) = queue.pop_front() {
        if excluded.contains(&commit_id) || !seen.insert(commit_id) {
            continue;
        }
        if total >= max_scan {
            tracing::warn!(
                max_scan,
                "merge shortlog commit scan exceeded limit; refusing to synthesize truncated count"
            );
            return Err(shortlog_scan_limit_error());
        }
        let commit = load(commit_id)
            .map_err(|msg| CliError::fatal(msg).with_stable_code(StableErrorCode::RepoCorrupt))?;
        total += 1;
        *author_counts.entry(commit.author.name.clone()).or_insert(0) += 1;
        if commit.committer.name != me && commit.committer.name != commit.author.name {
            *committer_counts
                .entry(commit.committer.name.clone())
                .or_insert(0) += 1;
        }
        if subjects.len() < limit {
            let subject = parse_commit_msg(&commit.message)
                .0
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            subjects.push(subject);
        }
        for parent in commit.parent_commit_ids {
            if !excluded.contains(&parent) && !seen.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }

    let mut authors: Vec<(String, usize)> = author_counts.into_iter().collect();
    authors.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut committers: Vec<(String, usize)> = committer_counts.into_iter().collect();
    committers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    Ok(SideSubjectsWithStats {
        side: SideSubjects { subjects, total },
        authors,
        committers,
    })
}

fn load_commit(commit_id: ObjectHash) -> Result<Commit, String> {
    load_object(&commit_id).map_err(|error| format!("failed to load commit {commit_id}: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use git_internal::internal::object::signature::{Signature, SignatureType};

    use super::*;

    fn synthetic_commit(seed: u8, parents: Vec<ObjectHash>, message: &str) -> Commit {
        let tree_id = ObjectHash::from_bytes(&[seed; 20]).expect("valid synthetic tree oid");
        let author = Signature::new(
            SignatureType::Author,
            "Test User".to_string(),
            "test@example.com".to_string(),
        );
        let committer = Signature::new(
            SignatureType::Committer,
            "Test User".to_string(),
            "test@example.com".to_string(),
        );
        Commit::new(author, committer, tree_id, parents, message)
    }

    fn linear_chain(count: usize) -> (HashMap<ObjectHash, Commit>, ObjectHash, ObjectHash) {
        let mut store = HashMap::new();
        let base = synthetic_commit(1, vec![], "base\n");
        let base_id = base.id;
        store.insert(base_id, base);

        let mut prev = base_id;
        for i in 1..=count {
            let c = synthetic_commit(
                (i as u8).wrapping_add(10),
                vec![prev],
                &format!("Commit #{i}\n"),
            );
            prev = c.id;
            store.insert(c.id, c);
        }
        (store, base_id, prev)
    }

    fn load_from<'a>(
        store: &'a HashMap<ObjectHash, Commit>,
    ) -> impl FnMut(ObjectHash) -> Result<Commit, String> + 'a {
        move |id| {
            store
                .get(&id)
                .cloned()
                .ok_or_else(|| format!("missing commit {id}"))
        }
    }

    #[test]
    fn side_subjects_reports_total() {
        let (store, base, tip) = linear_chain(5);
        let excluded = HashSet::from([base]);
        let side =
            unique_side_subjects_with(tip, &excluded, 3, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("walk succeeds");
        assert_eq!(side.total, 5);
    }

    #[test]
    fn side_subjects_total_counts_unique_commits() {
        // Diamond DAG: tip merges left and right, both sharing common ancestor `a` above `base`.
        let mut store = HashMap::new();
        let base = synthetic_commit(1, vec![], "base\n");
        let a = synthetic_commit(2, vec![base.id], "shared-a\n");
        let left = synthetic_commit(3, vec![a.id], "left\n");
        let right = synthetic_commit(4, vec![a.id], "right\n");
        let tip = synthetic_commit(5, vec![left.id, right.id], "diamond-tip\n");
        let base_id = base.id;
        let tip_id = tip.id;
        for c in [base, a, left, right, tip] {
            store.insert(c.id, c);
        }
        let excluded = HashSet::from([base_id]);
        let side = unique_side_subjects_with(
            tip_id,
            &excluded,
            2,
            MAX_SIDE_COMMITS_SCAN,
            load_from(&store),
        )
        .expect("diamond walk succeeds");
        assert_eq!(side.total, 4, "shared ancestor must be counted once");
    }

    #[test]
    fn side_subjects_respects_limit() {
        let (store, base, tip) = linear_chain(5);
        let excluded = HashSet::from([base]);
        let truncated =
            unique_side_subjects_with(tip, &excluded, 3, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("truncated walk");
        assert_eq!(truncated.subjects.len(), 3);
        assert_eq!(truncated.total, 5);

        let full =
            unique_side_subjects_with(tip, &excluded, 10, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("untruncated walk");
        assert_eq!(full.subjects.len(), 5);
        assert_eq!(full.total, 5);
    }

    #[test]
    fn truncated_header_reports_total() {
        let side = SideSubjects {
            subjects: vec!["C5".into(), "C4".into(), "C3".into()],
            total: 5,
        };
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        assert!(
            rendered.lines().any(|line| line == "* left: (5 commits)"),
            "expected `* left: (5 commits)` in:\n{rendered}"
        );
    }

    #[test]
    fn truncated_tail_is_ellipsis() {
        let side = SideSubjects {
            subjects: vec!["C5".into(), "C4".into(), "C3".into()],
            total: 5,
        };
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        assert_eq!(rendered.lines().last(), Some("  ..."));
    }

    #[test]
    fn truncated_lists_exactly_limit_subjects() {
        let (store, base, tip) = linear_chain(5);
        let excluded = HashSet::from([base]);
        let side =
            unique_side_subjects_with(tip, &excluded, 3, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("walk");
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        let expected =
            "Merge left\n\n* left: (5 commits)\n  Commit #5\n  Commit #4\n  Commit #3\n  ...";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn untruncated_has_no_count_header() {
        let side = SideSubjects {
            subjects: vec!["C2".into(), "C1".into()],
            total: 2,
        };
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        assert_eq!(rendered, "Merge left\n\n* left:\n  C2\n  C1");
        assert!(!rendered.contains("commits)"));
    }

    #[test]
    fn boundary_total_equals_limit_has_no_ellipsis() {
        let (store, base, tip) = linear_chain(3);
        let excluded = HashSet::from([base]);
        let side =
            unique_side_subjects_with(tip, &excluded, 3, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("walk");
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        assert_eq!(
            rendered,
            "Merge left\n\n* left:\n  Commit #3\n  Commit #2\n  Commit #1"
        );
        assert!(!rendered.contains("  ..."));
        assert!(!rendered.contains("commits)"));
    }

    #[test]
    fn zero_limit_adds_nothing() {
        let (store, base, tip) = linear_chain(3);
        let excluded = HashSet::from([base]);
        let side =
            unique_side_subjects_with(tip, &excluded, 0, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("walk");
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        assert_eq!(rendered, "Merge left");
    }

    #[test]
    fn empty_side_adds_nothing() {
        let (store, base, _tip) = linear_chain(1);
        let excluded = HashSet::from([base]);
        let side =
            unique_side_subjects_with(base, &excluded, 5, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("walk");
        assert_eq!(side.total, 0);
        assert!(side.subjects.is_empty());
        let rendered = render_shortlog("Merge left".to_string(), "left", None, &side);
        assert_eq!(rendered, "Merge left");
    }

    #[test]
    fn scan_limit_exceeded_fails_closed_with_stable_code() {
        let (store, base, tip) = linear_chain(5);
        let excluded = HashSet::from([base]);
        let err = unique_side_subjects_with(tip, &excluded, 2, 3, load_from(&store))
            .expect_err("exceeding scan limit must fail closed");
        assert_eq!(
            err.stable_code(),
            StableErrorCode::MergeShortlogScanLimitExceeded
        );
        assert_eq!(err.stable_code().as_str(), "LBR-MERGE-001");
        assert_eq!(err.exit_code(), 128);
        assert!(
            err.hints()
                .iter()
                .any(|hint| hint.as_str() == SHORTLOG_SCAN_LIMIT_HINT),
            "expected fixed hint `{SHORTLOG_SCAN_LIMIT_HINT}`, got: {:?}",
            err.hints()
        );
    }

    // -----------------------------------------------------------------------
    // issues/974 I974-01: decorated labels, subjects, and shortlog headers
    // -----------------------------------------------------------------------

    #[test]
    fn decorated_label_branch() {
        assert_eq!(decorated_label(&MergeTargetKind::Branch, "x"), "branch 'x'");
    }

    #[test]
    fn decorated_label_tag() {
        assert_eq!(decorated_label(&MergeTargetKind::Tag, "x"), "tag 'x'");
    }

    #[test]
    fn decorated_label_remote_tracking() {
        assert_eq!(
            decorated_label(
                &MergeTargetKind::RemoteTracking {
                    remote: "o".to_string(),
                },
                "o/x",
            ),
            "remote-tracking branch 'o/x'"
        );
    }

    #[test]
    fn decorated_label_commit() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            decorated_label(&MergeTargetKind::Commit, oid),
            format!("commit '{oid}'")
        );
    }

    #[test]
    fn default_message_branch_has_no_into_suffix() -> Result<(), String> {
        let oid = ObjectHash::from_bytes(&[7; 20]).map_err(|e| e.to_string())?;
        let target = MergeTarget {
            kind: MergeTargetKind::Branch,
            name: "x".to_string(),
            literal: "x".to_string(),
            oid,
            tag_message: None,
        };
        let msg = default_message(oid, &target, None, 0).map_err(|e| format!("{e:?}"))?;
        assert_eq!(msg, "Merge branch 'x'");
        assert!(!msg.contains(" into "));
        Ok(())
    }

    #[test]
    fn default_message_tag_subject() -> Result<(), String> {
        let oid = ObjectHash::from_bytes(&[8; 20]).map_err(|e| e.to_string())?;
        let target = MergeTarget {
            kind: MergeTargetKind::Tag,
            name: "c2".to_string(),
            literal: "c2".to_string(),
            oid,
            tag_message: None,
        };
        let msg = default_message(oid, &target, None, 0).map_err(|e| format!("{e:?}"))?;
        assert_eq!(msg, "Merge tag 'c2'");
        Ok(())
    }

    #[test]
    fn shortlog_header_uses_decorated_label() {
        let side = SideSubjects {
            subjects: vec!["commit 3".to_string()],
            total: 1,
        };
        let header = section_label(&MergeTargetKind::Tag, "c3");
        let rendered = render_shortlog("Merge tag 'c3'".to_string(), &header, None, &side);
        assert_eq!(rendered, "Merge tag 'c3'\n\n* tag 'c3':\n  commit 3");
    }

    #[test]
    fn shortlog_header_branch_unprefixed() {
        let side = SideSubjects {
            subjects: vec!["side commit".to_string()],
            total: 1,
        };
        let header = section_label(&MergeTargetKind::Branch, "side");
        let rendered = render_shortlog("Merge branch 'side'".to_string(), &header, None, &side);
        assert_eq!(rendered, "Merge branch 'side'\n\n* side:\n  side commit");
    }

    #[test]
    fn shortlog_header_commit_literal() {
        let side = SideSubjects {
            subjects: vec!["c2".to_string()],
            total: 1,
        };
        let header = section_label(&MergeTargetKind::Commit, "c2^{commit}");
        let rendered = render_shortlog(
            "Merge commit '0123456789abcdef0123456789abcdef01234567'".to_string(),
            &header,
            None,
            &side,
        );
        assert!(
            rendered.contains("\n\n* commit 'c2^{commit}':\n  c2"),
            "got:\n{rendered}"
        );
    }

    #[test]
    fn shortlog_annotated_tag_folds_message() {
        let side = SideSubjects {
            subjects: vec!["Left #1".to_string()],
            total: 1,
        };
        let header = section_label(&MergeTargetKind::Tag, "atag");
        let rendered = render_shortlog(
            "Merge tag 'atag'".to_string(),
            &header,
            Some("Annotated release note\n"),
            &side,
        );
        assert_eq!(
            rendered,
            "Merge tag 'atag'\n\nAnnotated release note\n\n* tag 'atag':\n  Left #1"
        );
    }

    #[test]
    fn shortlog_header_remote_tracking() {
        let side = SideSubjects {
            subjects: vec!["remote change".to_string()],
            total: 1,
        };
        let header = section_label(
            &MergeTargetKind::RemoteTracking {
                remote: "origin".to_string(),
            },
            "origin/x",
        );
        let rendered = render_shortlog(
            "Merge remote-tracking branch 'origin/x'".to_string(),
            &header,
            None,
            &side,
        );
        assert_eq!(
            rendered,
            "Merge remote-tracking branch 'origin/x'\n\n* remote-tracking branch 'origin/x':\n  remote change"
        );
    }

    #[test]
    fn extract_annotated_tag_message_strips_signatures_and_blank_lines() {
        assert_eq!(
            extract_annotated_tag_message("Release 1.0\n\nHighlights.\n\n\n"),
            Some("Release 1.0\n\nHighlights.".to_string())
        );
        assert_eq!(
            extract_annotated_tag_message(
                "Signed release\n-----BEGIN PGP SIGNATURE-----\nAAAA\n-----END PGP SIGNATURE-----\n"
            ),
            Some("Signed release".to_string())
        );
        assert_eq!(
            extract_annotated_tag_message(
                "SSH release\n-----BEGIN SSH SIGNATURE-----\nBBBB\n-----END SSH SIGNATURE-----\n"
            ),
            Some("SSH release".to_string())
        );
        assert_eq!(
            extract_annotated_tag_message(
                "-----BEGIN PGP SIGNATURE-----\nAAAA\n-----END PGP SIGNATURE-----\n"
            ),
            None
        );
        assert_eq!(extract_annotated_tag_message("   \n\n  "), None);
    }

    #[test]
    fn render_fmt_merge_msg_shortlog_places_tag_body_before_stats_and_shortlog() {
        let stats = SideSubjectsWithStats {
            side: SideSubjects {
                subjects: vec!["Left #2".to_string(), "Left #1".to_string()],
                total: 2,
            },
            authors: vec![("Other Author".to_string(), 1), ("A U Thor".to_string(), 1)],
            committers: vec![("Other Committer".to_string(), 1)],
        };
        let rendered = render_fmt_merge_msg_shortlog(
            "Merge tag 'atag'".to_string(),
            "tag 'atag'",
            Some("Tag subject\n\nTag body.\n\n"),
            &stats,
            Some("A U Thor"),
            "x",
        );
        assert_eq!(
            rendered,
            "Merge tag 'atag'\n\nTag subject\n\nTag body.\n\nx By Other Author (1) and A U Thor (1)\nx Via Other Committer\n* tag 'atag':\n  Left #2\n  Left #1"
        );

        let empty_side = SideSubjectsWithStats {
            side: SideSubjects {
                subjects: Vec::new(),
                total: 0,
            },
            authors: Vec::new(),
            committers: Vec::new(),
        };
        let tag_only = render_fmt_merge_msg_shortlog(
            "Merge tag 'atag'".to_string(),
            "tag 'atag'",
            Some("Only tag body"),
            &empty_side,
            None,
            "#",
        );
        assert_eq!(tag_only, "Merge tag 'atag'\n\nOnly tag body");
    }

    #[test]
    fn validate_into_name_rejects_empty_whitespace_and_control_chars() {
        assert!(validate_into_name("").is_err());
        assert!(validate_into_name("   \t ").is_err());
        assert!(validate_into_name("foo\nbar").is_err());
        assert!(validate_into_name("foo\rbar").is_err());
        assert!(validate_into_name("foo\0bar").is_err());
        assert!(validate_into_name("main").is_ok());
        assert!(validate_into_name("release/1.0").is_ok());
    }

    #[test]
    fn suppress_dest_and_glob_matches_honor_wildmatch_pathname_and_reset() {
        // Unset -> suppresses main and master only.
        assert!(should_suppress_destination_from_values("main", &[]).expect("unset main"));
        assert!(should_suppress_destination_from_values("master", &[]).expect("unset master"));
        assert!(!should_suppress_destination_from_values("other", &[]).expect("unset other"));

        // Empty string clears defaults.
        assert!(
            !should_suppress_destination_from_values("main", &[String::new()])
                .expect("empty clear")
        );

        // Append-after-empty-clear: foo & main NOT suppressed, bar IS suppressed.
        let append_after_clear = vec!["foo".to_string(), String::new(), "bar".to_string()];
        assert!(
            !should_suppress_destination_from_values("foo", &append_after_clear)
                .expect("cleared foo")
        );
        assert!(
            !should_suppress_destination_from_values("main", &append_after_clear)
                .expect("cleared main")
        );
        assert!(
            should_suppress_destination_from_values("bar", &append_after_clear)
                .expect("appended bar")
        );

        // WM_PATHNAME wildmatch semantics.
        assert!(glob_matches("release/*", "release/1.0").expect("release/* hit"));
        assert!(!glob_matches("release/*", "release/1/2").expect("release/* no slash"));
        assert!(glob_matches("release/**", "release/1/2").expect("release/** hit"));
        assert!(glob_matches("a/**/b", "a/b").expect("a/**/b zero dirs"));
        assert!(glob_matches("a/**/b", "a/x/y/b").expect("a/**/b nested"));
        assert!(glob_matches("[a-z]*", "other").expect("char class"));
        assert!(!glob_matches("rel[a-z]*", "release/1.0").expect("char class no slash"));
        assert!(!glob_matches("[!m]ain", "main").expect("negated class miss"));
        assert!(glob_matches("[!m]ain", "xain").expect("negated class ! hit"));
        assert!(glob_matches("[^m]ain", "xain").expect("negated class ^ hit"));
        assert!(glob_matches("foo\\*bar", "foo*bar").expect("escaped star hit"));
        assert!(!glob_matches("foo\\*bar", "fooxbar").expect("escaped star miss"));
        assert!(glob_matches("foo\\?bar", "foo?bar").expect("escaped qmark hit"));
        assert!(!glob_matches("foo\\?bar", "fooxbar").expect("escaped qmark miss"));
        assert!(!glob_matches("a?c", "a/c").expect("qmark no slash"));
        assert!(glob_matches("a?c", "abc").expect("qmark hit"));
        assert!(glob_matches("[]a]", "]").expect("leading ] in class"));
        assert!(glob_matches("[a-]", "-").expect("trailing - in class"));
    }

    #[test]
    fn suppress_dest_rejects_oversized_pattern_and_handles_max_length_iteratively() {
        // Oversized pattern and destination return actionable errors instead of
        // allocating a quadratic matrix or overflowing the call stack.
        let oversized_pattern = "a/".repeat(MAX_SUPPRESS_DEST_PATTERN_BYTES / 2 + 1);
        let err = should_suppress_destination_from_values("main", &[oversized_pattern])
            .expect_err("oversized merge.suppressDest pattern must fail");
        assert!(
            err.contains("exceeds maximum supported length"),
            "expected actionable length error, got: {err}"
        );

        let oversized_dest = "b".repeat(MAX_SUPPRESS_DEST_VALUE_BYTES + 1);
        let dest_err =
            should_suppress_destination_from_values(&oversized_dest, &["b*".to_string()])
                .expect_err("oversized destination must fail");
        assert!(
            dest_err.contains("exceeds maximum supported length"),
            "expected actionable destination length error, got: {dest_err}"
        );

        // Cleared oversized pattern followed by empty reset does not poison active rules.
        let reset_oversized = vec![
            "x".repeat(MAX_SUPPRESS_DEST_PATTERN_BYTES + 16),
            String::new(),
            "release/*".to_string(),
        ];
        assert!(
            should_suppress_destination_from_values("release/1.0", &reset_oversized)
                .expect("cleared oversized pattern should not fail")
        );

        // Deep wildcard pattern at the upper bound runs iteratively without stack overflow.
        let deep_pattern = "**/".repeat(1000) + "target";
        assert!(deep_pattern.len() <= MAX_SUPPRESS_DEST_PATTERN_BYTES);
        let deep_value = "d/".repeat(500) + "target";
        assert!(glob_matches(&deep_pattern, &deep_value).expect("deep iterative match"));
        assert!(!glob_matches(&deep_pattern, &(deep_value + "-miss")).expect("deep mismatch"));
    }
}
