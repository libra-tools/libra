//! Default merge-message rendering, including the `merge.log` shortlog block.

use std::collections::{HashSet, VecDeque};

use git_internal::{hash::ObjectHash, internal::object::commit::Commit};

use crate::{
    command::load_object,
    common_utils::parse_commit_msg,
    utils::error::{CliError, StableErrorCode},
};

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
/// with optional `# By ...` / `# Via ...` attribution lines prefixed before the
/// `* <header>:` bullet (ADR-I975-04).
pub(crate) fn render_fmt_merge_msg_shortlog(
    mut message: String,
    section_header: &str,
    side_with_stats: &SideSubjectsWithStats,
    current_user: Option<&str>,
    comment_char: &str,
) -> String {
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
}
