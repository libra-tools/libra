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

pub(crate) fn default_message(
    current: ObjectHash,
    target: ObjectHash,
    upstream: &str,
    head_name: Option<&str>,
    log_limit: usize,
) -> Result<String, String> {
    let message = match head_name {
        Some(head_name) => format!("Merge {upstream} into {head_name}"),
        None => format!("Merge {upstream}"),
    };
    append_shortlog(message, current, target, upstream, log_limit)
}

/// Append the Git-style target-side shortlog to an already-resolved message.
/// This is used when an explicit CLI `-m` is combined with `--log`; config-only
/// `merge.log` is suppressed by the caller for explicit messages.
pub(crate) fn append_shortlog(
    message: String,
    current: ObjectHash,
    target: ObjectHash,
    upstream: &str,
    log_limit: usize,
) -> Result<String, String> {
    if log_limit == 0 {
        return Ok(message);
    }

    let excluded = reachable_ids(current)?;
    let side = unique_side_subjects(target, &excluded, log_limit).map_err(|err| err.to_string())?;
    Ok(render_shortlog(message, upstream, &side))
}

fn render_shortlog(mut message: String, upstream: &str, side: &SideSubjects) -> String {
    if side.total == 0 || side.subjects.is_empty() {
        return message;
    }
    let truncated = side.total > side.subjects.len();
    if truncated {
        message.push_str(&format!("\n\n* {upstream}: ({} commits)", side.total));
    } else {
        message.push_str(&format!("\n\n* {upstream}:"));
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
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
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
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
        assert_eq!(rendered.lines().last(), Some("  ..."));
    }

    #[test]
    fn truncated_lists_exactly_limit_subjects() {
        let (store, base, tip) = linear_chain(5);
        let excluded = HashSet::from([base]);
        let side =
            unique_side_subjects_with(tip, &excluded, 3, MAX_SIDE_COMMITS_SCAN, load_from(&store))
                .expect("walk");
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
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
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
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
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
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
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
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
        let rendered = render_shortlog("Merge left".to_string(), "left", &side);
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
}
