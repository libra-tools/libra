use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            commit::Commit,
            signature::{Signature, SignatureType},
            tag::Tag,
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        },
    },
};

use super::{
    CompiledSparsePatterns, LoadedCommit, LoadedTag, LoadedTree, ObjectFilter, ObjectFilterSpec,
    ObjectWalkBudget, ObjectWalkOptions, ObjectWalkSource, ParentCountFilter, PendingObject,
    PendingObjectKind, ResolvedTarget, RevListArgs, RevListEntry, RevListEvent, RevListInputItem,
    RevListMissingInfo, RevListObject, RevListOutput, RevListSelectedCommit, RevProbeResult,
    UninterestingObject, classify_rev_list_items, classify_unsupported_options,
    collect_head_tree_closure_with_budget, collect_reachable_commits_with_budget,
    collect_rev_list_events, collect_rev_list_events_with_budget,
    commit_changes_matching_pathspecs, commit_matches_message, commit_matches_parent_count,
    commit_prefix_marker, compute_boundary_entries_with_budget, filter_commits_by_ancestry_path,
    format_rev_list_object, format_rev_list_object_nul, human_bytes, include_tip_hash_with_budget,
    indent_commit_message, mark_cherry_equivalents_with_source, oid_peels_to_commit,
    one_relevant_parent, parent_count_filter, parse_filter_spec, parse_rev_list_count,
    patch_signature_from_blobs, peel_object_endpoint_with_budget, ref_is_hidden,
    resolve_rev_list_counts, rev_list_message_filter, rev_list_spec::RevListSide,
    rewrite_commit_parents, sort_rev_list_commits, sort_rev_list_commits_topo,
    stage_index_entries_with_budget, validate_disk_usage_format,
    validate_nul_terminated_combinations, walk_date_priority_with_budget, wildmatch,
    write_rev_list_header_output_with_source,
};
use crate::{
    command::rev_list_input::{
        git_namespace_prefix, ref_is_hidden_in_namespace, scan_rev_list_inputs,
    },
    internal::shallow::ShallowSet,
    utils::error::StableErrorCode,
};

fn test_signature(timestamp: usize) -> Signature {
    Signature {
        signature_type: SignatureType::Committer,
        name: "tester".to_string(),
        email: "tester@example.com".to_string(),
        timestamp,
        timezone: "+0000".to_string(),
    }
}

fn test_hash(byte: u8) -> ObjectHash {
    ObjectHash::from_bytes_for_kind(
        git_internal::hash::get_hash_kind(),
        &vec![byte; git_internal::hash::get_hash_kind().size()],
    )
    .expect("test hash bytes should match active hash kind")
}

fn test_commit(id: ObjectHash, timestamp: usize) -> Commit {
    Commit {
        id,
        tree_id: id,
        parent_commit_ids: Vec::new(),
        author: test_signature(timestamp),
        committer: test_signature(timestamp),
        message: "test".to_string(),
    }
}

fn test_commit_with_parent_count(id: ObjectHash, timestamp: usize, parent_count: u8) -> Commit {
    let mut commit = test_commit(id, timestamp);
    commit.parent_commit_ids = (0..parent_count)
        .map(|offset| test_hash(offset + 1))
        .collect();
    commit
}

#[test]
fn test_rev_list_args_default() {
    let args = RevListArgs::try_parse_from(["rev-list"]).unwrap();
    assert!(args.specs.is_empty());
    assert!(!args.parents);
    assert!(!args.timestamp);
    assert!(!args.merges);
    assert!(!args.no_merges);
    assert!(!args.no_min_parents);
    assert!(!args.no_max_parents);
    assert!(!args.left_right);
    assert!(!args.left_only);
    assert!(!args.right_only);
    assert!(!args.cherry_pick);
    assert!(!args.cherry_mark);
    assert!(!args.cherry);
    assert!(!args.children);
    assert!(args.min_parents.is_empty());
    assert!(args.max_parents.is_empty());
}

#[test]
fn test_rev_list_args_with_spec() {
    let args = RevListArgs::try_parse_from(["rev-list", "HEAD~1"]).unwrap();
    assert_eq!(args.specs, vec!["HEAD~1"]);
}

#[test]
fn test_rev_list_args_with_multiple_specs() {
    let args =
        RevListArgs::try_parse_from(["rev-list", "main", "^feature", "main..topic"]).unwrap();
    assert_eq!(args.specs, vec!["main", "^feature", "main..topic"]);
}

#[test]
fn test_rev_list_args_parse_count_controls() {
    let args =
        RevListArgs::try_parse_from(["rev-list", "-n", "2", "--skip", "1", "--count", "HEAD"])
            .unwrap();
    let counts = resolve_rev_list_counts(&args).unwrap();
    assert_eq!(counts.max_count, Some(2));
    assert_eq!(counts.skip, 1);
    assert!(args.count);
    assert_eq!(args.specs, vec!["HEAD"]);
}

#[test]
fn test_rev_list_args_parse_parent_and_timestamp_output() {
    let args =
        RevListArgs::try_parse_from(["rev-list", "--parents", "--timestamp", "HEAD"]).unwrap();
    assert!(args.parents);
    assert!(args.timestamp);
    assert_eq!(args.specs, vec!["HEAD"]);

    let args = RevListArgs::try_parse_from(["rev-list", "--children", "HEAD"]).unwrap();
    assert!(args.children);
    assert_eq!(args.specs, vec!["HEAD"]);

    let args = RevListArgs::try_parse_from(["rev-list", "--parents", "--children", "HEAD"]);
    assert!(args.is_err());
}

#[test]
fn test_rev_list_args_parse_side_and_cherry_filters() {
    let args =
        RevListArgs::try_parse_from(["rev-list", "--left-right", "--cherry-pick", "main...topic"])
            .unwrap();
    assert!(args.left_right);
    assert!(args.cherry_pick);
    assert_eq!(args.specs, vec!["main...topic"]);

    let args = RevListArgs::try_parse_from(["rev-list", "--left-only", "--right-only"]);
    assert!(args.is_err());

    let args = RevListArgs::try_parse_from(["rev-list", "--cherry-pick", "--cherry-mark"]);
    assert!(args.is_err());

    let args = RevListArgs::try_parse_from(["rev-list", "--cherry", "main...topic"]).unwrap();
    assert!(args.cherry);
    assert_eq!(args.specs, vec!["main...topic"]);
}

#[test]
fn test_rev_list_args_parse_message_grep_filters() {
    let args =
        RevListArgs::try_parse_from(["rev-list", "--grep", "Alpha", "--grep", "Beta", "HEAD"])
            .unwrap();

    assert_eq!(args.grep, vec!["Alpha", "Beta"]);
    assert_eq!(args.specs, vec!["HEAD"]);
}

#[test]
fn test_rev_list_args_parse_parent_count_filters() {
    let args = RevListArgs::try_parse_from([
        "rev-list",
        "--merges",
        "--no-merges",
        "--min-parents",
        "1",
        "--max-parents",
        "2",
        "HEAD",
    ])
    .unwrap();
    assert!(args.merges);
    assert!(args.no_merges);
    let counts = resolve_rev_list_counts(&args).unwrap();
    assert_eq!(counts.min_parents, Some(1));
    assert_eq!(counts.max_parents, Some(2));
    assert_eq!(args.specs, vec!["HEAD"]);
}

#[test]
fn test_rev_list_args_parse_parent_count_reset_filters() {
    let args = RevListArgs::try_parse_from([
        "rev-list",
        "--min-parents",
        "1",
        "--max-parents",
        "1",
        "--no-min-parents",
        "--no-max-parents",
        "HEAD",
    ])
    .unwrap();
    assert!(args.no_min_parents);
    assert!(args.no_max_parents);
    assert_eq!(args.specs, vec!["HEAD"]);
}

#[test]
fn test_parent_count_filter_combines_aliases_and_explicit_bounds() {
    let merges = RevListArgs::try_parse_from(["rev-list", "--merges"]).unwrap();
    assert_eq!(
        parent_count_filter(&merges, &resolve_rev_list_counts(&merges).unwrap()),
        ParentCountFilter { min: 2, max: None }
    );

    let no_merges = RevListArgs::try_parse_from(["rev-list", "--no-merges"]).unwrap();
    assert_eq!(
        parent_count_filter(&no_merges, &resolve_rev_list_counts(&no_merges).unwrap()),
        ParentCountFilter {
            min: 0,
            max: Some(1)
        }
    );

    let empty_intersection =
        RevListArgs::try_parse_from(["rev-list", "--merges", "--no-merges"]).unwrap();
    assert_eq!(
        parent_count_filter(
            &empty_intersection,
            &resolve_rev_list_counts(&empty_intersection).unwrap()
        ),
        ParentCountFilter {
            min: 2,
            max: Some(1)
        }
    );

    let reset_min =
        RevListArgs::try_parse_from(["rev-list", "--merges", "--no-min-parents"]).unwrap();
    assert_eq!(
        parent_count_filter(&reset_min, &resolve_rev_list_counts(&reset_min).unwrap()),
        ParentCountFilter { min: 0, max: None }
    );

    let reset_max =
        RevListArgs::try_parse_from(["rev-list", "--no-merges", "--no-max-parents"]).unwrap();
    assert_eq!(
        parent_count_filter(&reset_max, &resolve_rev_list_counts(&reset_max).unwrap()),
        ParentCountFilter { min: 0, max: None }
    );
}

#[test]
fn test_commit_matches_parent_count_filter() {
    let root = test_commit_with_parent_count(test_hash(0x10), 1, 0);
    let single = test_commit_with_parent_count(test_hash(0x20), 2, 1);
    let merge = test_commit_with_parent_count(test_hash(0x30), 3, 2);
    let single_parent = ParentCountFilter {
        min: 1,
        max: Some(1),
    };

    assert!(!commit_matches_parent_count(&root, single_parent));
    assert!(commit_matches_parent_count(&single, single_parent));
    assert!(!commit_matches_parent_count(&merge, single_parent));
}

#[tokio::test]
async fn test_commit_matches_message_uses_regex_or_semantics() {
    let mut commit = test_commit(test_hash(0x40), 1);
    commit.message = "Alpha topic".to_string();
    let args =
        RevListArgs::try_parse_from(["rev-list", "--grep", "Beta", "--grep", "Alpha.*topic"])
            .unwrap();
    let filter = rev_list_message_filter(&args)
        .await
        .expect("valid grep regex")
        .expect("grep filter should be present");

    assert!(commit_matches_message(&commit, Some(&filter)));

    let args = RevListArgs::try_parse_from(["rev-list", "--grep", "alpha"]).unwrap();
    let filter = rev_list_message_filter(&args)
        .await
        .expect("valid grep regex")
        .expect("grep filter should be present");

    assert!(!commit_matches_message(&commit, Some(&filter)));
}

#[test]
fn test_sort_rev_list_commits_preserves_equal_timestamp_order() {
    let high = test_hash(0xff);
    let low = test_hash(0x01);
    let mut commits = vec![test_commit(high, 1), test_commit(low, 1)];

    sort_rev_list_commits(&mut commits);

    assert_eq!(commits[0].id, high);
    assert_eq!(commits[1].id, low);
}

#[test]
fn test_sort_rev_list_commits_orders_newest_first() {
    let old = test_hash(0x01);
    let new = test_hash(0xff);
    let mut commits = vec![test_commit(old, 1), test_commit(new, 2)];

    sort_rev_list_commits(&mut commits);

    assert_eq!(commits[0].id, new);
    assert_eq!(commits[1].id, old);
}

#[test]
fn rl01_parse_count_leading_space() {
    assert_eq!(parse_rev_list_count(" \t7").unwrap(), 7);
}

#[test]
fn rl01_parse_count_sign() {
    assert_eq!(parse_rev_list_count("+3").unwrap(), 3);
}

#[test]
fn rl01_parse_count_trailing() {
    let err = parse_rev_list_count("7 ").unwrap_err();
    assert_eq!(err.message(), "'7 ': not an integer");
}

#[test]
fn rl01_parse_count_overflow() {
    assert!(parse_rev_list_count("2147483648").is_err());
}

#[test]
fn rl19_validate_disk_usage_value() {
    let err = validate_disk_usage_format("typo").unwrap_err();
    assert_eq!(
        err.message(),
        "invalid value for '--disk-usage=<format>': 'typo', the only allowed format is 'human'"
    );
}

#[test]
fn rl02_render_object_without_name() {
    let obj = RevListObject {
        oid: "94cb0eb5dd7d7427095bdce335effc1f13582448".to_string(),
        path: String::new(),
    };
    assert_eq!(
        format_rev_list_object(&obj, false),
        "94cb0eb5dd7d7427095bdce335effc1f13582448"
    );
}

#[test]
fn rl03_indent_message() {
    assert_eq!(
        indent_commit_message("\n\nsubj\n\nbody\n\n\n"),
        "    subj\n    \n    body\n"
    );
}

#[test]
fn rl04_frame_object_with_path() {
    let obj = RevListObject {
        oid: "ac3e272b72bbf89def8657766b855d0656630ed4".to_string(),
        path: "wanted_file".to_string(),
    };
    assert_eq!(
        format_rev_list_object_nul(&obj, true),
        b"ac3e272b72bbf89def8657766b855d0656630ed4\0path=wanted_file\0"
    );
}

#[test]
fn rl04_frame_root_tree() {
    let obj = RevListObject {
        oid: "94cb0eb5dd7d7427095bdce335effc1f13582448".to_string(),
        path: String::new(),
    };
    assert_eq!(
        format_rev_list_object_nul(&obj, true),
        b"94cb0eb5dd7d7427095bdce335effc1f13582448\0"
    );
}

#[tokio::test]
async fn rl05_classify_rest_are_paths() {
    let items = vec![
        RevListInputItem::Spec("HEAD".to_string()),
        RevListInputItem::Spec("wanted_file".to_string()),
        RevListInputItem::Spec("foo".to_string()),
    ];
    let (rev_items, paths) = classify_rev_list_items(
        &items,
        false,
        |spec| async move {
            if spec == "HEAD" {
                RevProbeResult::Valid
            } else {
                RevProbeResult::NotFound
            }
        },
        |path| Ok(matches!(path, "wanted_file" | "foo")),
    )
    .await
    .expect("classification should succeed");
    let revs: Vec<String> = rev_items
        .into_iter()
        .filter_map(|item| match item {
            RevListInputItem::Spec(spec) => Some(spec),
            _ => None,
        })
        .collect();
    assert_eq!(
        (revs, paths),
        (
            vec!["HEAD".to_string()],
            vec!["wanted_file".to_string(), "foo".to_string()]
        )
    );
}

fn scan_for_rl06_test(tokens: &[&str]) -> Vec<RevListInputItem> {
    let mut root = crate::cli::build_cli_command();
    root.build();
    let rev_list_cmd = root
        .find_subcommand("rev-list")
        .expect("rev-list subcommand should exist");
    let os_args: Vec<OsString> = tokens.iter().map(OsString::from).collect();
    scan_rev_list_inputs(&os_args, rev_list_cmd)
}

#[test]
fn rl06_scan_repeated_not() {
    assert_eq!(
        scan_for_rl06_test(&["main", "--not", "--not", "feat"]),
        vec![
            RevListInputItem::Spec("main".to_string()),
            RevListInputItem::Not,
            RevListInputItem::Not,
            RevListInputItem::Spec("feat".to_string()),
        ]
    );
}

#[test]
fn rl06_scan_all_not_all() {
    assert_eq!(
        scan_for_rl06_test(&["--all", "--not", "--all"]),
        vec![
            RevListInputItem::All,
            RevListInputItem::Not,
            RevListInputItem::All,
        ]
    );
}

#[test]
fn rl06_scan_skips_option_values() {
    assert_eq!(
        scan_for_rl06_test(&["--author", "x", "--grep", "y", "main"]),
        vec![
            RevListInputItem::Opt {
                raw: "--author".to_string(),
                is_global: false,
            },
            RevListInputItem::Opt {
                raw: "--grep".to_string(),
                is_global: false,
            },
            RevListInputItem::Spec("main".to_string()),
        ]
    );
}

#[test]
fn rl06_scan_stops_at_dashdash() {
    assert_eq!(
        scan_for_rl06_test(&["main", "--", "--not"]),
        vec![
            RevListInputItem::Spec("main".to_string()),
            RevListInputItem::DashDash,
        ]
    );
}

#[test]
fn rl06_scan_short_cluster_separated() {
    assert_eq!(
        scan_for_rl06_test(&["-qn", "2", "main", "--not", "feat"]),
        vec![
            RevListInputItem::Opt {
                raw: "-qn".to_string(),
                is_global: false,
            },
            RevListInputItem::Spec("main".to_string()),
            RevListInputItem::Not,
            RevListInputItem::Spec("feat".to_string()),
        ]
    );
}

#[test]
fn rl06_scan_short_cluster_attached() {
    assert_eq!(
        scan_for_rl06_test(&["-qn2", "main"]),
        vec![
            RevListInputItem::Opt {
                raw: "-qn2".to_string(),
                is_global: false,
            },
            RevListInputItem::Spec("main".to_string()),
        ]
    );
}

#[test]
fn rl07_wildmatch_star_crosses_slash() {
    assert!(wildmatch("refs/remotes/*", "refs/remotes/origin/main"));
}

#[test]
fn rl07_wildmatch_question() {
    assert!(wildmatch("t?", "t1"));
}

#[test]
fn rl07_wildmatch_bracket() {
    assert!(wildmatch("[a-f]eat", "feat"));
}

#[test]
fn rl08_hide_match_last_wins() {
    let rules = vec![
        "refs/heads/feat".to_string(),
        "!refs/heads/feat".to_string(),
    ];
    assert!(!ref_is_hidden("refs/heads/feat", &rules));
}

#[test]
fn rl08_hide_match_component_boundary() {
    let rules = vec!["refs/heads/fe".to_string()];
    assert!(!ref_is_hidden("refs/heads/feat", &rules));
}

#[derive(Clone)]
enum MockLoadError {
    InvalidTree,
    InvalidCommit,
    CorruptInfo(String),
    PermissionDenied,
}

impl MockLoadError {
    fn to_git_error(&self) -> GitError {
        match self {
            Self::InvalidTree => GitError::InvalidTreeObject,
            Self::InvalidCommit => GitError::InvalidCommitObject,
            Self::CorruptInfo(msg) => GitError::InvalidObjectInfo(msg.clone()),
            Self::PermissionDenied => GitError::IOError(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "permission denied",
            )),
        }
    }
}

struct MockObjectWalkSource {
    object_types: HashMap<ObjectHash, ObjectType>,
    tags: HashMap<ObjectHash, Tag>,
    tag_raw_bytes: HashMap<ObjectHash, usize>,
    commits: HashMap<ObjectHash, Commit>,
    commit_raw_bytes: HashMap<ObjectHash, usize>,
    raw_commits: HashMap<ObjectHash, Vec<u8>>,
    trees: HashMap<ObjectHash, Tree>,
    tree_raw_bytes: HashMap<ObjectHash, usize>,
    blobs: HashMap<ObjectHash, Vec<u8>>,
    blob_raw_bytes: HashMap<ObjectHash, usize>,
    commit_errors: HashMap<ObjectHash, MockLoadError>,
    tree_errors: HashMap<ObjectHash, MockLoadError>,
    blob_errors: HashMap<ObjectHash, MockLoadError>,
    blob_sizes: HashMap<ObjectHash, u64>,
}

impl MockObjectWalkSource {
    fn new() -> Self {
        Self {
            object_types: HashMap::new(),
            tags: HashMap::new(),
            tag_raw_bytes: HashMap::new(),
            commits: HashMap::new(),
            commit_raw_bytes: HashMap::new(),
            raw_commits: HashMap::new(),
            trees: HashMap::new(),
            tree_raw_bytes: HashMap::new(),
            blobs: HashMap::new(),
            blob_raw_bytes: HashMap::new(),
            commit_errors: HashMap::new(),
            tree_errors: HashMap::new(),
            blob_errors: HashMap::new(),
            blob_sizes: HashMap::new(),
        }
    }
}

impl ObjectWalkSource for MockObjectWalkSource {
    fn probe_object_type_local(
        &self,
        oid: &ObjectHash,
        max_tag_bytes: u64,
    ) -> Result<ObjectType, GitError> {
        let kind = if let Some(&kind) = self.object_types.get(oid) {
            kind
        } else if self.tags.contains_key(oid) {
            ObjectType::Tag
        } else if self.commits.contains_key(oid) {
            ObjectType::Commit
        } else if self.trees.contains_key(oid) {
            ObjectType::Tree
        } else if self.blobs.contains_key(oid) || self.blob_sizes.contains_key(oid) {
            ObjectType::Blob
        } else {
            return Err(GitError::ObjectNotFound(oid.to_string()));
        };
        if kind == ObjectType::Tag
            && let Some(&raw) = self.tag_raw_bytes.get(oid)
            && raw as u64 > max_tag_bytes
        {
            return Err(GitError::InvalidObjectInfo(format!(
                "tag object {oid} exceeds {max_tag_bytes} bytes"
            )));
        }
        Ok(kind)
    }

    fn load_tag_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<LoadedTag, GitError> {
        let tag = self
            .tags
            .get(oid)
            .cloned()
            .ok_or_else(|| GitError::ObjectNotFound(oid.to_string()))?;
        let raw_bytes = self
            .tag_raw_bytes
            .get(oid)
            .copied()
            .unwrap_or_else(|| tag.tag_name.len() + tag.message.len() + 64);
        if raw_bytes as u64 > max_bytes {
            return Err(GitError::InvalidObjectInfo(format!(
                "tag object {oid} payload of {raw_bytes} bytes exceeds preview limit of {max_bytes} bytes"
            )));
        }
        Ok(LoadedTag { tag, raw_bytes })
    }

    fn load_commit_local(
        &self,
        oid: &ObjectHash,
        max_bytes: u64,
    ) -> Result<LoadedCommit, GitError> {
        if let Some(err) = self.commit_errors.get(oid) {
            return Err(err.to_git_error());
        }
        let commit = self
            .commits
            .get(oid)
            .cloned()
            .ok_or_else(|| GitError::ObjectNotFound(oid.to_string()))?;
        let raw_bytes = self
            .commit_raw_bytes
            .get(oid)
            .copied()
            .unwrap_or_else(|| commit.message.len() + 128);
        if raw_bytes as u64 > max_bytes {
            return Err(GitError::InvalidObjectInfo(format!(
                "commit object {oid} payload of {raw_bytes} bytes exceeds preview limit of {max_bytes} bytes"
            )));
        }
        Ok(LoadedCommit { commit, raw_bytes })
    }

    fn load_tree_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<LoadedTree, GitError> {
        if let Some(err) = self.tree_errors.get(oid) {
            return Err(err.to_git_error());
        }
        let tree = self
            .trees
            .get(oid)
            .cloned()
            .ok_or_else(|| GitError::ObjectNotFound(oid.to_string()))?;
        let raw_bytes = self.tree_raw_bytes.get(oid).copied().unwrap_or_else(|| {
            tree.tree_items
                .iter()
                .map(|item| item.name.len() + 28)
                .sum()
        });
        if raw_bytes as u64 > max_bytes {
            return Err(GitError::InvalidObjectInfo(format!(
                "tree object {oid} payload of {raw_bytes} bytes exceeds preview limit of {max_bytes} bytes"
            )));
        }
        Ok(LoadedTree { tree, raw_bytes })
    }

    fn load_blob_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, GitError> {
        if let Some(err) = self.blob_errors.get(oid) {
            return Err(err.to_git_error());
        }
        let data = self
            .blobs
            .get(oid)
            .cloned()
            .ok_or_else(|| GitError::ObjectNotFound(oid.to_string()))?;
        let raw_bytes = self.blob_raw_bytes.get(oid).copied().unwrap_or(data.len());
        if raw_bytes as u64 > max_bytes {
            return Err(GitError::InvalidObjectInfo(format!(
                "blob object {oid} payload of {raw_bytes} bytes exceeds preview limit of {max_bytes} bytes"
            )));
        }
        Ok(data)
    }

    fn load_raw_commit_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, GitError> {
        if let Some(err) = self.commit_errors.get(oid) {
            return Err(err.to_git_error());
        }
        let raw = self
            .raw_commits
            .get(oid)
            .cloned()
            .ok_or_else(|| GitError::ObjectNotFound(oid.to_string()))?;
        let raw_bytes = self.commit_raw_bytes.get(oid).copied().unwrap_or(raw.len());
        if raw_bytes as u64 > max_bytes {
            return Err(GitError::InvalidObjectInfo(format!(
                "commit object {oid} payload of {raw_bytes} bytes exceeds preview limit of {max_bytes} bytes"
            )));
        }
        Ok(raw)
    }

    fn decoded_blob_size_local(&self, oid: &ObjectHash) -> Result<Option<u64>, GitError> {
        Ok(self.blob_sizes.get(oid).copied())
    }
}

fn mock_selected_commit(
    id: ObjectHash,
    tree_id: ObjectHash,
    timestamp: usize,
) -> RevListSelectedCommit {
    let mut commit = test_commit(id, timestamp);
    commit.tree_id = tree_id;
    RevListSelectedCommit {
        commit,
        side: None,
        cherry_equivalent: false,
    }
}

#[test]
fn rl09_pending_explicit_before_commit_trees() {
    let commit_id = test_hash(0x10);
    let commit_tree_id = test_hash(0x11);
    let pending_tree_id = test_hash(0x22);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        commit_tree_id,
        Tree {
            id: commit_tree_id,
            tree_items: Vec::new(),
        },
    );
    source.trees.insert(
        pending_tree_id,
        Tree {
            id: pending_tree_id,
            tree_items: Vec::new(),
        },
    );

    let commits = vec![mock_selected_commit(commit_id, commit_tree_id, 100)];
    let pending = vec![PendingObject {
        oid: pending_tree_id,
        kind: PendingObjectKind::Tree,
        name: "x".to_string(),
        user_provided: true,
    }];
    let excluded = HashSet::new();
    let provided = HashSet::from([commit_id]);
    let filter = ObjectFilter::default();

    let outcome = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &pending,
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .expect("walk should succeed");

    let object_oids: Vec<String> = outcome
        .events
        .iter()
        .filter_map(|event| match event {
            RevListEvent::Object(idx) => outcome.objects.get(*idx).map(|obj| obj.oid.clone()),
            RevListEvent::Commit(_) => None,
        })
        .collect();
    assert_eq!(
        object_oids,
        vec![pending_tree_id.to_string(), commit_tree_id.to_string()]
    );
}

#[test]
fn rl11_events_interleaved() {
    let c1_id = test_hash(0x01);
    let c2_id = test_hash(0x02);
    let t1_id = test_hash(0x11);
    let b1_id = test_hash(0x12);
    let t2_id = test_hash(0x21);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        t1_id,
        Tree {
            id: t1_id,
            tree_items: vec![TreeItem::new(TreeItemMode::Blob, b1_id, "a".to_string())],
        },
    );
    source.trees.insert(
        t2_id,
        Tree {
            id: t2_id,
            tree_items: Vec::new(),
        },
    );

    let commits = vec![
        mock_selected_commit(c1_id, t1_id, 200),
        mock_selected_commit(c2_id, t2_id, 100),
    ];
    let excluded = HashSet::new();
    let provided = HashSet::from([c1_id]);
    let filter = ObjectFilter::default();

    let outcome = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &[],
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: true,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .expect("interleaved walk should succeed");

    assert_eq!(
        outcome.events,
        vec![
            RevListEvent::Commit(0),
            RevListEvent::Object(0),
            RevListEvent::Object(1),
            RevListEvent::Commit(1),
            RevListEvent::Object(2),
        ]
    );
    assert_eq!(
        outcome.objects,
        vec![
            RevListObject {
                oid: t1_id.to_string(),
                path: String::new(),
            },
            RevListObject {
                oid: b1_id.to_string(),
                path: "a".to_string(),
            },
            RevListObject {
                oid: t2_id.to_string(),
                path: String::new(),
            },
        ]
    );
}

#[test]
fn rev_list_event_stores_index_without_duplicating_payload() {
    assert!(
        std::mem::size_of::<RevListEvent>() <= 2 * std::mem::size_of::<usize>(),
        "RevListEvent must store only an index rather than duplicating RevListObject payloads"
    );
}

#[test]
fn rev_list_objects_corrupt_root_tree_fails_closed() {
    let commit_id = test_hash(0x31);
    let root_tree_id = test_hash(0x32);
    let mut source = MockObjectWalkSource::new();
    source
        .tree_errors
        .insert(root_tree_id, MockLoadError::InvalidTree);

    let commits = vec![mock_selected_commit(commit_id, root_tree_id, 100)];
    let excluded = HashSet::new();
    let provided = HashSet::from([commit_id]);
    let filter = ObjectFilter::default();

    let err = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &[],
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .err()
    .expect("corrupt root tree must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert_eq!(err.exit_code(), 128);
}

#[test]
fn rev_list_objects_corrupt_child_tree_fails_closed_in_normal_and_depth_modes() {
    let commit_id = test_hash(0x41);
    let root_tree_id = test_hash(0x42);
    let child_tree_id = test_hash(0x43);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        root_tree_id,
        Tree {
            id: root_tree_id,
            tree_items: vec![TreeItem::new(
                TreeItemMode::Tree,
                child_tree_id,
                "sub".to_string(),
            )],
        },
    );
    source
        .tree_errors
        .insert(child_tree_id, MockLoadError::InvalidTree);

    let commits = vec![mock_selected_commit(commit_id, root_tree_id, 100)];
    let excluded = HashSet::new();
    let provided = HashSet::from([commit_id]);

    for filter in [
        ObjectFilter::default(),
        ObjectFilter::new(vec![ObjectFilterSpec::TreeDepth(3)]),
    ] {
        let err = collect_rev_list_events(
            &source,
            &commits,
            &ObjectWalkOptions {
                excluded_commits: &excluded,
                pending_objects: &[],
                uninteresting_objects: &[],
                provided_commits: &provided,
                pathspecs: &[],
                in_commit_order: false,
                filter: &filter,
                filter_provided_objects: false,
                filter_print_omitted: false,
            },
        )
        .err()
        .expect("corrupt child subtree must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        assert_eq!(err.exit_code(), 128);
        assert!(
            err.message().contains("sub"),
            "diagnostic should mention child path: {}",
            err.message()
        );
    }
}

#[test]
fn rev_list_objects_unreadable_tree_propagates_io_error() {
    let commit_id = test_hash(0x51);
    let root_tree_id = test_hash(0x52);
    let child_tree_id = test_hash(0x53);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        root_tree_id,
        Tree {
            id: root_tree_id,
            tree_items: vec![TreeItem::new(
                TreeItemMode::Tree,
                child_tree_id,
                "secret".to_string(),
            )],
        },
    );
    source
        .tree_errors
        .insert(child_tree_id, MockLoadError::PermissionDenied);

    let commits = vec![mock_selected_commit(commit_id, root_tree_id, 100)];
    let excluded = HashSet::new();
    let provided = HashSet::from([commit_id]);
    let filter = ObjectFilter::default();

    let err = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &[],
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .err()
    .expect("unreadable subtree must propagate I/O error");
    assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
    assert_eq!(err.exit_code(), 128);
}

#[test]
fn rev_list_objects_missing_tree_stops_descent_for_missing_probe() {
    let commit_id = test_hash(0x61);
    let root_tree_id = test_hash(0x62);
    let missing_child_id = test_hash(0x63);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        root_tree_id,
        Tree {
            id: root_tree_id,
            tree_items: vec![TreeItem::new(
                TreeItemMode::Tree,
                missing_child_id,
                "missing_sub".to_string(),
            )],
        },
    );

    let commits = vec![mock_selected_commit(commit_id, root_tree_id, 100)];
    let excluded = HashSet::new();
    let provided = HashSet::from([commit_id]);
    let filter = ObjectFilter::default();

    let outcome = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &[],
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .expect("genuinely missing child tree should stop descent cleanly for --missing");
    assert_eq!(
        outcome.objects,
        vec![
            RevListObject {
                oid: root_tree_id.to_string(),
                path: String::new(),
            },
            RevListObject {
                oid: missing_child_id.to_string(),
                path: "missing_sub".to_string(),
            },
        ]
    );
}

#[test]
fn rev_list_objects_corrupt_excluded_objects_fail_closed() {
    let commit_id = test_hash(0x71);
    let root_tree_id = test_hash(0x72);
    let excluded_commit_id = test_hash(0x73);
    let bad_uninteresting_tree = test_hash(0x74);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        root_tree_id,
        Tree {
            id: root_tree_id,
            tree_items: Vec::new(),
        },
    );
    source
        .commit_errors
        .insert(excluded_commit_id, MockLoadError::InvalidCommit);

    let commits = vec![mock_selected_commit(commit_id, root_tree_id, 100)];
    let excluded = HashSet::from([excluded_commit_id.to_string()]);
    let provided = HashSet::from([commit_id]);
    let filter = ObjectFilter::default();

    let err = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &[],
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .err()
    .expect("corrupt excluded commit must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // Corrupt uninteresting tree must also fail closed.
    source.commit_errors.clear();
    source
        .tree_errors
        .insert(bad_uninteresting_tree, MockLoadError::InvalidTree);
    let empty_excluded = HashSet::new();
    let uninteresting = vec![UninterestingObject {
        oid: bad_uninteresting_tree,
        kind: PendingObjectKind::Tree,
    }];
    let err = collect_rev_list_events(
        &source,
        &commits,
        &ObjectWalkOptions {
            excluded_commits: &empty_excluded,
            pending_objects: &[],
            uninteresting_objects: &uninteresting,
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    )
    .err()
    .expect("corrupt uninteresting tree must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
}

#[test]
fn rev_list_head_tree_closure_corrupt_unreadable_and_cycle_fail_closed() {
    let head_oid = test_hash(0x81);
    let root_tree_id = test_hash(0x82);
    let child_tree_id = test_hash(0x83);

    // 1. Corrupt HEAD commit fails closed.
    let mut source = MockObjectWalkSource::new();
    source
        .commit_errors
        .insert(head_oid, MockLoadError::InvalidCommit);
    let mut budget = ObjectWalkBudget::default();
    let err = collect_head_tree_closure_with_budget(&source, head_oid, &mut budget)
        .expect_err("corrupt HEAD commit must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 2. Corrupt HEAD root tree fails closed.
    let mut head_commit = test_commit(head_oid, 100);
    head_commit.tree_id = root_tree_id;
    source.commit_errors.clear();
    source.commits.insert(head_oid, head_commit);
    source
        .tree_errors
        .insert(root_tree_id, MockLoadError::InvalidTree);
    let mut budget = ObjectWalkBudget::default();
    let err = collect_head_tree_closure_with_budget(&source, head_oid, &mut budget)
        .expect_err("corrupt HEAD root tree must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 2b. Corrupt HEAD child tree (InvalidObjectInfo) fails closed.
    source.tree_errors.clear();
    source.trees.insert(
        root_tree_id,
        Tree {
            id: root_tree_id,
            tree_items: vec![TreeItem::new(
                TreeItemMode::Tree,
                child_tree_id,
                "dir".to_string(),
            )],
        },
    );
    source.tree_errors.insert(
        child_tree_id,
        MockLoadError::CorruptInfo("object integrity mismatch".to_string()),
    );
    let mut budget = ObjectWalkBudget::default();
    let err = collect_head_tree_closure_with_budget(&source, head_oid, &mut budget)
        .expect_err("corrupt HEAD subtree must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 3. Unreadable child tree propagates IoReadFailed.
    source
        .tree_errors
        .insert(child_tree_id, MockLoadError::PermissionDenied);
    let mut budget = ObjectWalkBudget::default();
    let err = collect_head_tree_closure_with_budget(&source, head_oid, &mut budget)
        .expect_err("unreadable HEAD subtree must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);

    // 4. Tree cycle in HEAD fails closed.
    source.tree_errors.clear();
    source.trees.insert(
        child_tree_id,
        Tree {
            id: child_tree_id,
            tree_items: vec![TreeItem::new(
                TreeItemMode::Tree,
                root_tree_id,
                "loop".to_string(),
            )],
        },
    );
    let mut budget = ObjectWalkBudget::default();
    let err = collect_head_tree_closure_with_budget(&source, head_oid, &mut budget)
        .expect_err("tree cycle in HEAD must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("cycle detected"));

    // 5. Genuinely missing child subtree stops cleanly.
    source.trees.remove(&child_tree_id);
    let mut budget = ObjectWalkBudget::default();
    let (trees, _) = collect_head_tree_closure_with_budget(&source, head_oid, &mut budget)
        .expect("missing HEAD subtree should skip cleanly");
    assert_eq!(trees, HashSet::from([root_tree_id]));
}

#[test]
fn rev_list_objects_budget_enforces_per_tree_and_cumulative_byte_caps() {
    let commit_id = test_hash(0x91);
    let root_tree_id = test_hash(0x92);
    let blob_a = test_hash(0x93);
    let blob_b = test_hash(0x94);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        root_tree_id,
        Tree {
            id: root_tree_id,
            tree_items: vec![
                TreeItem::new(TreeItemMode::Blob, blob_a, "a".repeat(256)),
                TreeItem::new(TreeItemMode::Blob, blob_b, "b".repeat(256)),
            ],
        },
    );
    source.tree_raw_bytes.insert(root_tree_id, 600);

    let commits = vec![mock_selected_commit(commit_id, root_tree_id, 100)];
    let excluded = HashSet::new();
    let provided = HashSet::from([commit_id]);
    let filter = ObjectFilter::default();
    let opts = ObjectWalkOptions {
        excluded_commits: &excluded,
        pending_objects: &[],
        uninteresting_objects: &[],
        provided_commits: &provided,
        pathspecs: &[],
        in_commit_order: false,
        filter: &filter,
        filter_provided_objects: false,
        filter_print_omitted: false,
    };

    // 1. Per-tree byte cap fails closed before parsing.
    let mut tree_cap_budget = ObjectWalkBudget::new(1000, 64 * 1024, 512, 4096);
    let err = collect_rev_list_events_with_budget(&source, &commits, &opts, &mut tree_cap_budget)
        .err()
        .expect("tree exceeding max_tree_bytes must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(
        err.message().contains("exceeds preview limit"),
        "expected per-tree cap error, got: {}",
        err.message()
    );

    // 2. Cumulative memory budget fails closed even when per-tree read fits.
    let mut cumulative_budget = ObjectWalkBudget::new(1000, 900, 4096, 4096);
    let err = collect_rev_list_events_with_budget(&source, &commits, &opts, &mut cumulative_budget)
        .err()
        .expect("walk exceeding cumulative max_bytes must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(
        err.message().contains("maximum memory budget"),
        "expected memory budget error, got: {}",
        err.message()
    );

    // 3. Same walk succeeds with sufficient byte budget.
    let mut ok_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 4096);
    let ok = collect_rev_list_events_with_budget(&source, &commits, &opts, &mut ok_budget)
        .expect("walk within budget should succeed");
    assert_eq!(ok.objects.len(), 3);

    // 4. HEAD tree closure helper enforces both per-tree and cumulative byte caps.
    let mut head_commit = test_commit(commit_id, 100);
    head_commit.tree_id = root_tree_id;
    source.commits.insert(commit_id, head_commit);
    let mut tight_tree_budget = ObjectWalkBudget::new(1000, 64 * 1024, 512, 4096);
    let err = collect_head_tree_closure_with_budget(&source, commit_id, &mut tight_tree_budget)
        .expect_err("HEAD tree exceeding max_tree_bytes must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    let mut tight_total_budget = ObjectWalkBudget::new(1000, 700, 4096, 4096);
    let err = collect_head_tree_closure_with_budget(&source, commit_id, &mut tight_total_budget)
        .expect_err("HEAD tree exceeding cumulative max_bytes must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
}

#[test]
fn rev_list_endpoint_peeling_uses_bounded_type_probe_and_tag_limits() {
    let huge_blob_id = test_hash(0xa1);
    let huge_tree_id = test_hash(0xa2);
    let commit_id = test_hash(0xa3);
    let oversized_tag_id = test_hash(0xa4);
    let cycle_tag_a = test_hash(0xa5);
    let cycle_tag_b = test_hash(0xa6);

    let mut source = MockObjectWalkSource::new();
    // Blobs and trees registered only by type (no payload) prove header-only probing.
    source.object_types.insert(huge_blob_id, ObjectType::Blob);
    source.object_types.insert(huge_tree_id, ObjectType::Tree);
    source.object_types.insert(commit_id, ObjectType::Commit);
    source.tags.insert(
        oversized_tag_id,
        Tag {
            id: oversized_tag_id,
            object_hash: commit_id,
            object_type: ObjectType::Commit,
            tag_name: "v-huge".to_string(),
            tagger: test_signature(100),
            message: "oversized".to_string(),
        },
    );
    source.tag_raw_bytes.insert(oversized_tag_id, 4096);

    // 1. Blob and tree endpoints probe without loading bodies.
    let mut budget = ObjectWalkBudget::new(1000, 4096, 512, 512).with_max_tag_bytes(1024);
    let blob_ep = peel_object_endpoint_with_budget(&source, huge_blob_id, "HEAD:big", &mut budget)
        .expect("blob endpoint should probe via header only");
    assert_eq!(
        blob_ep.target,
        ResolvedTarget::Blob(huge_blob_id, "big".to_string())
    );
    let tree_ep =
        peel_object_endpoint_with_budget(&source, huge_tree_id, "HEAD^{tree}", &mut budget)
            .expect("tree endpoint should probe via header only");
    assert_eq!(
        tree_ep.target,
        ResolvedTarget::Tree(huge_tree_id, String::new())
    );

    // 2. Oversized tag fails closed before allocation.
    let err = peel_object_endpoint_with_budget(&source, oversized_tag_id, "v-huge", &mut budget)
        .expect_err("oversized tag must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 3. Tag cycle fails closed.
    source.tags.insert(
        cycle_tag_a,
        Tag {
            id: cycle_tag_a,
            object_hash: cycle_tag_b,
            object_type: ObjectType::Tag,
            tag_name: "ta".to_string(),
            tagger: test_signature(100),
            message: String::new(),
        },
    );
    source.tags.insert(
        cycle_tag_b,
        Tag {
            id: cycle_tag_b,
            object_hash: cycle_tag_a,
            object_type: ObjectType::Tag,
            tag_name: "tb".to_string(),
            tagger: test_signature(100),
            message: String::new(),
        },
    );
    let err = peel_object_endpoint_with_budget(&source, cycle_tag_a, "ta", &mut budget)
        .expect_err("tag cycle must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("tag cycle"));
}

#[test]
fn rev_list_commit_history_walks_enforce_per_commit_and_cumulative_budgets() {
    let c1_id = test_hash(0xb1);
    let c2_id = test_hash(0xb2);
    let c3_id = test_hash(0xb3);

    let mut c1 = test_commit(c1_id, 100);
    c1.message = "a".repeat(400);
    let mut c2 = test_commit(c2_id, 200);
    c2.parent_commit_ids = vec![c1_id];
    c2.message = "b".repeat(400);
    let mut c3 = test_commit(c3_id, 300);
    c3.parent_commit_ids = vec![c2_id];
    c3.message = "c".repeat(400);

    let mut source = MockObjectWalkSource::new();
    source.commits.insert(c1_id, c1);
    source.commits.insert(c2_id, c2);
    source.commits.insert(c3_id, c3);
    source.commit_raw_bytes.insert(c1_id, 2048);
    let shallow = ShallowSet::empty();

    // 1. Per-commit byte cap fails closed across all 4 commit selection paths.
    let mut per_commit_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 1024);
    let mut inc = Vec::new();
    let mut inc_ids = HashSet::new();
    let err = include_tip_hash_with_budget(
        &source,
        c1_id,
        &mut inc,
        &mut inc_ids,
        &mut per_commit_budget,
    )
    .expect_err("--no-walk must reject oversized commit");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    for first_parent in [false, true] {
        let mut b = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 1024);
        let err =
            collect_reachable_commits_with_budget(&source, c3_id, first_parent, &shallow, &mut b)
                .expect_err("reachable commit walk must reject oversized parent commit");
        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    }

    let mut dp_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 1024);
    let err = walk_date_priority_with_budget(&source, c3_id, false, None, &shallow, &mut dp_budget)
        .expect_err("date-priority walk must reject oversized parent commit");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 2. Cumulative memory budget fails closed when retained commit history grows past max_bytes.
    //    Use small raw_bytes so reads fit under the dynamic per-read limit and exercise
    //    the retained/frame cumulative memory cap directly.
    source.commit_raw_bytes.clear();
    source.commit_raw_bytes.insert(c1_id, 64);
    source.commit_raw_bytes.insert(c2_id, 64);
    source.commit_raw_bytes.insert(c3_id, 64);
    let mut tight_total = ObjectWalkBudget::new(1000, 1200, 4096, 4096);
    let err =
        collect_reachable_commits_with_budget(&source, c3_id, false, &shallow, &mut tight_total)
            .expect_err("reachable BFS must fail closed on cumulative commit memory budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(
        err.message().contains("maximum memory budget"),
        "expected memory budget refusal, got: {}",
        err.message()
    );

    let mut tight_fp = ObjectWalkBudget::new(1000, 1200, 4096, 4096);
    let err = collect_reachable_commits_with_budget(&source, c3_id, true, &shallow, &mut tight_fp)
        .expect_err("first-parent walk must fail closed on cumulative commit memory budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    let mut tight_dp = ObjectWalkBudget::new(1000, 1200, 4096, 4096);
    let err = walk_date_priority_with_budget(&source, c3_id, false, None, &shallow, &mut tight_dp)
        .expect_err("date-priority walk must fail closed on cumulative commit memory budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
}

#[test]
fn rev_list_indexed_objects_and_pending_paths_enforce_walk_budget() {
    let mut index = Index::new();
    for i in 0u8..8 {
        let path = format!("{}/file_{i}", "dir".repeat(80));
        index.add(IndexEntry::new_from_blob(path, test_hash(0xc0 + i), 10));
    }

    // 1. `--indexed-objects` staging charges retained paths BEFORE materializing all entries.
    let mut pending = Vec::new();
    let mut uninteresting = Vec::new();
    let mut pending_frame_bytes = 0usize;
    let mut tight_budget = ObjectWalkBudget::new(1000, 1024, 4096, 4096);
    let err = stage_index_entries_with_budget(
        &index,
        false,
        &mut pending,
        &mut uninteresting,
        &mut tight_budget,
        &mut pending_frame_bytes,
    )
    .expect_err("index staging must fail closed when retained paths exceed budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("maximum memory budget"));
    assert!(
        pending.len() < 8,
        "staging must stop before cloning all 8 large index paths"
    );

    // 2. ObjectWalkState::new also charges pending_objects paths directly.
    let large_pending = vec![PendingObject {
        oid: test_hash(0xd1),
        kind: PendingObjectKind::Blob,
        name: "p".repeat(2048),
        user_provided: true,
    }];
    let source = MockObjectWalkSource::new();
    let excluded = HashSet::new();
    let provided = HashSet::new();
    let filter = ObjectFilter::default();
    let mut pending_budget = ObjectWalkBudget::new(1000, 1024, 4096, 4096);
    let err = collect_rev_list_events_with_budget(
        &source,
        &[],
        &ObjectWalkOptions {
            excluded_commits: &excluded,
            pending_objects: &large_pending,
            uninteresting_objects: &[],
            provided_commits: &provided,
            pathspecs: &[],
            in_commit_order: false,
            filter: &filter,
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
        &mut pending_budget,
    )
    .err()
    .expect("ObjectWalkState::new must reject pending_objects paths exceeding budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("maximum memory budget"));
}

#[test]
fn rev_list_ref_peeling_charges_cumulative_tag_budget() {
    let commit_id = test_hash(0xe1);
    let t1_id = test_hash(0xe2);
    let t2_id = test_hash(0xe3);
    let t3_id = test_hash(0xe4);

    let mut source = MockObjectWalkSource::new();
    source.object_types.insert(commit_id, ObjectType::Commit);
    for (id, target, target_type, name) in [
        (t3_id, commit_id, ObjectType::Commit, "t3"),
        (t2_id, t3_id, ObjectType::Tag, "t2"),
        (t1_id, t2_id, ObjectType::Tag, "t1"),
    ] {
        source.tags.insert(
            id,
            Tag {
                id,
                object_hash: target,
                object_type: target_type,
                tag_name: name.to_string(),
                tagger: test_signature(100),
                message: String::new(),
            },
        );
        source.tag_raw_bytes.insert(id, 500);
    }

    // 1. Single chain of 3 * 500 = 1500 bytes exceeds 1200-byte cumulative budget.
    let mut chain_budget = ObjectWalkBudget::new(1000, 1200, 4096, 4096).with_max_tag_bytes(1024);
    let err = oid_peels_to_commit(&source, t1_id, "refs/custom/t1", &mut chain_budget)
        .expect_err("cumulative ref peeling tag reads must exhaust shared budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 2. Separate ref peels sharing the same budget accumulate decoded bytes across calls.
    let mut shared_budget = ObjectWalkBudget::new(1000, 800, 4096, 4096).with_max_tag_bytes(1024);
    assert!(
        oid_peels_to_commit(&source, t3_id, "refs/custom/a", &mut shared_budget)
            .expect("first 500-byte tag peel fits")
    );
    let err = oid_peels_to_commit(&source, t3_id, "refs/custom/b", &mut shared_budget)
        .expect_err("second 500-byte tag peel must exceed 800-byte shared budget");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
}

#[test]
fn rev_list_boundary_commits_enforce_shared_budget_and_fail_closed_on_corrupt() {
    let p1_id = test_hash(0xe5);
    let p2_id = test_hash(0xe6);
    let missing_id = test_hash(0xe7);
    let tip_id = test_hash(0xe8);

    let mut p1 = test_commit(p1_id, 100);
    p1.message = "p1".to_string();
    let mut p2 = test_commit(p2_id, 110);
    p2.message = "p2".to_string();
    let mut tip = test_commit(tip_id, 200);
    tip.parent_commit_ids = vec![p1_id, p2_id];

    let selected = vec![RevListSelectedCommit {
        commit: tip,
        side: None,
        cherry_equivalent: false,
    }];
    let args = RevListArgs::parse_from(["rev-list", "--boundary"]);

    // 1. Corrupt boundary parent fails closed (never silently dropped).
    let mut corrupt_source = MockObjectWalkSource::new();
    corrupt_source
        .commit_errors
        .insert(p1_id, MockLoadError::InvalidCommit);
    corrupt_source.commits.insert(p2_id, p2.clone());
    let mut ok_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 4096);
    let err =
        compute_boundary_entries_with_budget(&corrupt_source, &selected, &args, &mut ok_budget)
            .expect_err("corrupt boundary parent commit must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 2. Missing boundary parent (e.g., shallow graft) is skipped cleanly.
    let mut shallow_tip = test_commit(tip_id, 200);
    shallow_tip.parent_commit_ids = vec![missing_id, p2_id];
    let shallow_selected = vec![RevListSelectedCommit {
        commit: shallow_tip,
        side: None,
        cherry_equivalent: false,
    }];
    let mut missing_source = MockObjectWalkSource::new();
    missing_source.commits.insert(p2_id, p2.clone());
    missing_source.commit_raw_bytes.insert(p2_id, 64);
    let mut shallow_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 4096);
    let entries = compute_boundary_entries_with_budget(
        &missing_source,
        &shallow_selected,
        &args,
        &mut shallow_budget,
    )
    .expect("missing shallow boundary parent should be skipped");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].commit, p2_id.to_string());

    // 3. Cumulative budget rejects boundary commits once decoded/retained bytes exceed budget.
    let mut valid_source = MockObjectWalkSource::new();
    valid_source.commits.insert(p1_id, p1);
    valid_source.commits.insert(p2_id, p2);
    valid_source.commit_raw_bytes.insert(p1_id, 600);
    valid_source.commit_raw_bytes.insert(p2_id, 600);
    let mut tight_budget = ObjectWalkBudget::new(1000, 1000, 4096, 4096);
    let err =
        compute_boundary_entries_with_budget(&valid_source, &selected, &args, &mut tight_budget)
            .expect_err("boundary commits exceeding shared budget must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 4. Boundary setup collections (`output_ids`, `boundary_children`, `first_parent_boundary`)
    //    are charged as active frame bytes before loading any boundary commit.
    let mut many_selected = Vec::new();
    for i in 0u8..8 {
        let mut c = test_commit(test_hash(0x10 + i), 300 + usize::from(i));
        c.parent_commit_ids = vec![p1_id, p2_id];
        many_selected.push(RevListSelectedCommit {
            commit: c,
            side: None,
            cherry_equivalent: false,
        });
    }
    let empty_source = MockObjectWalkSource::new();
    // `output_ids` alone for 8 commits exceeds 256 bytes.
    let mut output_ids_budget = ObjectWalkBudget::new(1000, 256, 4096, 4096);
    let err = compute_boundary_entries_with_budget(
        &empty_source,
        &many_selected,
        &args,
        &mut output_ids_budget,
    )
    .expect_err("output_ids setup exceeding budget must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("maximum memory budget"));

    // `--boundary --children` charges `boundary_children` map + child Vec entries.
    let children_args = RevListArgs::parse_from(["rev-list", "--boundary", "--children"]);
    let mut children_budget = ObjectWalkBudget::new(1000, 800, 4096, 4096);
    let err = compute_boundary_entries_with_budget(
        &empty_source,
        &many_selected,
        &children_args,
        &mut children_budget,
    )
    .expect_err("boundary_children setup exceeding budget must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("maximum memory budget"));

    // `--boundary --first-parent --parents` charges `first_parent_boundary` entries.
    let fp_args =
        RevListArgs::parse_from(["rev-list", "--boundary", "--first-parent", "--parents"]);
    let mut fp_selected = Vec::new();
    for i in 0u8..6 {
        let mut c = test_commit(test_hash(0x20 + i), 300 + usize::from(i));
        c.parent_commit_ids = vec![test_hash(0x30 + i)];
        fp_selected.push(RevListSelectedCommit {
            commit: c,
            side: None,
            cherry_equivalent: false,
        });
    }
    // 6 output_ids (~480 B) fit, but adding 6 `first_parent_boundary` entries (~960 B) exceeds 640 B.
    let mut fp_budget = ObjectWalkBudget::new(1000, 640, 4096, 4096);
    let err =
        compute_boundary_entries_with_budget(&empty_source, &fp_selected, &fp_args, &mut fp_budget)
            .expect_err("first_parent_boundary setup exceeding budget must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("maximum memory budget"));
}

#[test]
fn rev_list_pathspec_filter_detects_mode_only_change() {
    let parent_id = test_hash(0xd8);
    let child_id = test_hash(0xd9);
    let parent_tree_id = test_hash(0xda);
    let child_tree_id = test_hash(0xdb);
    let same_blob_id = test_hash(0xdc);

    let mut parent = test_commit(parent_id, 100);
    parent.tree_id = parent_tree_id;
    let mut child = test_commit(child_id, 200);
    child.tree_id = child_tree_id;
    child.parent_commit_ids = vec![parent_id];

    let parent_tree = Tree {
        id: parent_tree_id,
        tree_items: vec![TreeItem::new(
            TreeItemMode::Blob,
            same_blob_id,
            "script.sh".to_string(),
        )],
    };
    let child_tree = Tree {
        id: child_tree_id,
        tree_items: vec![TreeItem::new(
            TreeItemMode::BlobExecutable,
            same_blob_id,
            "script.sh".to_string(),
        )],
    };

    let mut source = MockObjectWalkSource::new();
    source.commits.insert(parent_id, parent);
    source.trees.insert(parent_tree_id, parent_tree);
    source.trees.insert(child_tree_id, child_tree);

    let shallow = ShallowSet::empty();
    let mut budget = ObjectWalkBudget::default();
    assert!(
        commit_changes_matching_pathspecs(
            &source,
            &child,
            &[PathBuf::from("script.sh")],
            &shallow,
            &mut budget,
        )
        .expect("mode-only pathspec check should succeed"),
        "mode-only 100644 -> 100755 change must be detected by pathspec filter"
    );
    assert!(
        !commit_changes_matching_pathspecs(
            &source,
            &child,
            &[PathBuf::from("other.txt")],
            &shallow,
            &mut budget,
        )
        .expect("unrelated pathspec check should succeed"),
        "unrelated pathspec must not match mode-only change on script.sh"
    );
}

#[test]
fn rev_list_header_output_enforces_shared_budget_across_commits_and_boundaries() {
    let c1 = test_hash(0xe9);
    let c2 = test_hash(0xea);
    let b1 = test_hash(0xeb);

    let raw_commit = format!(
        "tree {}\nauthor T <t@t> 100 +0000\ncommitter T <t@t> 100 +0000\n\n{}\n",
        test_hash(0xec),
        "m".repeat(450)
    )
    .into_bytes();

    let mut source = MockObjectWalkSource::new();
    source.raw_commits.insert(c1, raw_commit.clone());
    source.raw_commits.insert(c2, raw_commit.clone());
    source.raw_commits.insert(b1, raw_commit.clone());
    let raw_len = raw_commit.len();

    let output = RevListOutput {
        input: "HEAD".to_string(),
        inputs: vec!["HEAD".to_string()],
        commits: vec![c1.to_string(), c2.to_string()],
        boundary: vec![RevListEntry {
            commit: b1.to_string(),
            side: None,
            cherry_equivalent: None,
            parents: Vec::new(),
            children: Vec::new(),
            timestamp: None,
            boundary: true,
        }],
        objects: Vec::new(),
        missing: Vec::new(),
        missing_info: Vec::new(),
        missing_print_info: false,
        omitted: Vec::new(),
        graph: false,
        pretty_spec: None,
        commit_objects: Vec::new(),
        bitmap_disk_usage_bytes: None,
        entries: None,
        total: 2,
        count_fields: Vec::new(),
        count_only: false,
        parents: false,
        children: false,
        timestamp: false,
        reverse: false,
        objects_edge: false,
        no_object_names: false,
        header: true,
        nul_terminated: false,
        in_commit_order: false,
        events: None,
        first_parent: false,
        author: None,
        committer: None,
        grep: Vec::new(),
        pathspecs: Vec::new(),
        left_right: false,
        left_only: false,
        right_only: false,
        cherry_pick: false,
        cherry_mark: false,
        cherry: false,
        since: None,
        until: None,
        merges: false,
        no_merges: false,
        min_parents: None,
        max_parents: None,
        no_min_parents: false,
        no_max_parents: false,
        max_count: None,
        skip: 0,
    };

    // 1. Cumulative budget allowing 2 raw commits but not the 3rd (boundary) fails closed.
    let mut tight_budget = ObjectWalkBudget::new(1000, raw_len * 2 + 100, 4096, 4096);
    let mut out_buf = Vec::new();
    let err =
        write_rev_list_header_output_with_source(&mut out_buf, &output, &source, &mut tight_budget)
            .expect_err(
                "--header must enforce shared cumulative budget across listed + boundary commits",
            );
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 2. Sufficient budget renders all 3 commits cleanly.
    let mut ok_budget = ObjectWalkBudget::new(1000, raw_len * 4, 4096, 4096);
    let mut ok_buf = Vec::new();
    write_rev_list_header_output_with_source(&mut ok_buf, &output, &source, &mut ok_budget)
        .expect("--header within budget should succeed");
    assert_eq!(ok_buf.iter().filter(|&&b| b == 0).count(), 3);
}

#[test]
fn rev_list_cherry_filtering_enforces_blob_tree_commit_and_cumulative_budgets() {
    let base_commit_id = test_hash(0xf0);
    let left_commit_id = test_hash(0xf1);
    let right_commit_id = test_hash(0xf2);
    let base_tree_id = test_hash(0xf3);
    let mod_tree_id = test_hash(0xf4);
    let base_blob_id = test_hash(0xf5);
    let mod_blob_id = test_hash(0xf6);

    let mut base_commit = test_commit(base_commit_id, 100);
    base_commit.tree_id = base_tree_id;
    let mut left_commit = test_commit(left_commit_id, 200);
    left_commit.tree_id = mod_tree_id;
    left_commit.parent_commit_ids = vec![base_commit_id];
    let mut right_commit = test_commit(right_commit_id, 210);
    right_commit.tree_id = mod_tree_id;
    right_commit.parent_commit_ids = vec![base_commit_id];

    let base_tree = Tree {
        id: base_tree_id,
        tree_items: vec![TreeItem::new(
            TreeItemMode::Blob,
            base_blob_id,
            "file.txt".to_string(),
        )],
    };
    let mod_tree = Tree {
        id: mod_tree_id,
        tree_items: vec![TreeItem::new(
            TreeItemMode::Blob,
            mod_blob_id,
            "file.txt".to_string(),
        )],
    };

    let make_selected = || {
        vec![
            RevListSelectedCommit {
                commit: left_commit.clone(),
                side: Some(RevListSide::Left),
                cherry_equivalent: false,
            },
            RevListSelectedCommit {
                commit: right_commit.clone(),
                side: Some(RevListSide::Right),
                cherry_equivalent: false,
            },
        ]
    };

    let mut source = MockObjectWalkSource::new();
    source.commits.insert(base_commit_id, base_commit);
    source.commit_raw_bytes.insert(base_commit_id, 64);
    source.trees.insert(base_tree_id, base_tree);
    source.trees.insert(mod_tree_id, mod_tree);
    source.tree_raw_bytes.insert(base_tree_id, 64);
    source.tree_raw_bytes.insert(mod_tree_id, 64);
    source.blobs.insert(base_blob_id, b"hello\n".to_vec());
    source.blobs.insert(mod_blob_id, b"hello world\n".to_vec());
    let shallow = ShallowSet::empty();

    // 1. Per-blob cap rejects oversized blob before allocation.
    source.blob_raw_bytes.insert(mod_blob_id, 2048);
    let mut commits = make_selected();
    let mut blob_cap_budget =
        ObjectWalkBudget::new(1000, 64 * 1024, 4096, 4096).with_max_blob_bytes(1024);
    let err = mark_cherry_equivalents_with_source(
        &mut commits,
        &[],
        &source,
        &shallow,
        &mut blob_cap_budget,
    )
    .expect_err("oversized cherry blob must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(err.message().contains("exceeds preview limit"));
    source.blob_raw_bytes.clear();

    // 2. Per-commit cap rejects oversized parent commit.
    source.commit_raw_bytes.insert(base_commit_id, 2048);
    let mut commits = make_selected();
    let mut commit_cap_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 1024);
    let err = mark_cherry_equivalents_with_source(
        &mut commits,
        &[],
        &source,
        &shallow,
        &mut commit_cap_budget,
    )
    .expect_err("oversized cherry parent commit must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    source.commit_raw_bytes.insert(base_commit_id, 64);

    // 3. Per-tree cap rejects oversized tree.
    source.tree_raw_bytes.insert(mod_tree_id, 2048);
    let mut commits = make_selected();
    let mut tree_cap_budget = ObjectWalkBudget::new(1000, 64 * 1024, 1024, 4096);
    let err = mark_cherry_equivalents_with_source(
        &mut commits,
        &[],
        &source,
        &shallow,
        &mut tree_cap_budget,
    )
    .expect_err("oversized cherry tree must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    source.tree_raw_bytes.insert(mod_tree_id, 64);

    // 4. Cumulative budget across left + right cherry diffs fails closed.
    let large_old = vec![b'a'; 400];
    let large_new = vec![b'b'; 400];
    source.blobs.insert(base_blob_id, large_old);
    source.blobs.insert(mod_blob_id, large_new);
    let mut commits = make_selected();
    let mut tight_total = ObjectWalkBudget::new(1000, 1500, 4096, 4096);
    let err =
        mark_cherry_equivalents_with_source(&mut commits, &[], &source, &shallow, &mut tight_total)
            .expect_err("cherry diffs exceeding shared cumulative budget must fail closed");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);

    // 5. Sufficient budget succeeds and marks left & right cherry-equivalent.
    let mut commits = make_selected();
    let mut ok_budget = ObjectWalkBudget::new(1000, 64 * 1024, 4096, 4096);
    mark_cherry_equivalents_with_source(&mut commits, &[], &source, &shallow, &mut ok_budget)
        .expect("cherry filtering within budget should succeed");
    assert!(commits[0].cherry_equivalent);
    assert!(commits[1].cherry_equivalent);
}

#[test]
fn rl12_parse_blob_limit_units() {
    let spec = parse_filter_spec("blob:limit=1k").expect("blob:limit=1k should parse");
    assert_eq!(spec, ObjectFilterSpec::BlobLimit(1024));
}

#[test]
fn rl12_parse_combine_parts() {
    let spec = parse_filter_spec("combine:blob:none+tree:1")
        .expect("combine:blob:none+tree:1 should parse");
    assert_eq!(
        spec,
        ObjectFilterSpec::Combine(vec![
            ObjectFilterSpec::BlobNone,
            ObjectFilterSpec::TreeDepth(1),
        ])
    );
}

#[test]
fn rl12_parse_rejects_bogus() {
    let err = parse_filter_spec("bogus").expect_err("bogus filter-spec must fail");
    assert_eq!(err.message(), "invalid filter-spec 'bogus'");
}

#[test]
fn rl13_signature_limited_to_pathspec() {
    let base_foo = test_hash(0x01);
    let new_foo = test_hash(0x02);
    let bar_v1 = test_hash(0x03);
    let bar_v2 = test_hash(0x04);

    let mut blobs = HashMap::new();
    blobs.insert(base_foo, b"Hallo\n".to_vec());
    blobs.insert(new_foo, b"Bello\n".to_vec());
    blobs.insert(bar_v1, b"Cello\n".to_vec());
    blobs.insert(bar_v2, b"Other\n".to_vec());

    let load = |oid: &ObjectHash| Ok(blobs.get(oid).cloned().unwrap_or_default());

    let sig_a = patch_signature_from_blobs(
        vec![(PathBuf::from("foo"), base_foo)],
        vec![
            (PathBuf::from("foo"), new_foo),
            (PathBuf::from("bar"), bar_v1),
        ],
        &["foo".to_string()],
        load,
    )
    .expect("signature A should succeed");

    let sig_b = patch_signature_from_blobs(
        vec![(PathBuf::from("foo"), base_foo)],
        vec![
            (PathBuf::from("foo"), new_foo),
            (PathBuf::from("bar"), bar_v2),
        ],
        &["foo".to_string()],
        load,
    )
    .expect("signature B should succeed");

    assert!(sig_a.is_some());
    assert_eq!(sig_a, sig_b);
}

#[test]
fn rl14_marker_left() {
    assert_eq!(
        commit_prefix_marker(
            false,
            Some(RevListSide::Left),
            Some(false),
            true,
            true,
            false
        ),
        "<"
    );
}

#[test]
fn rl14_marker_right() {
    assert_eq!(
        commit_prefix_marker(
            false,
            Some(RevListSide::Right),
            Some(false),
            true,
            true,
            false
        ),
        ">"
    );
}

#[test]
fn rl14_marker_equivalent() {
    assert_eq!(
        commit_prefix_marker(
            false,
            Some(RevListSide::Right),
            Some(true),
            true,
            true,
            false
        ),
        "="
    );
}

#[test]
fn rl15_relevant_single_parent() {
    let parent = test_hash(0x01);
    let excluded = HashSet::new();
    let bottoms = HashSet::new();
    assert_eq!(
        one_relevant_parent(&[parent], &excluded, &bottoms),
        Some(parent)
    );
}

#[test]
fn rl15_relevant_one_of_two() {
    let relevant = test_hash(0x01);
    let uninteresting = test_hash(0x02);
    let excluded = HashSet::from([uninteresting]);
    let bottoms = HashSet::new();
    assert_eq!(
        one_relevant_parent(&[relevant, uninteresting], &excluded, &bottoms),
        Some(relevant)
    );
}

#[test]
fn rl15_relevant_two_returns_none() {
    let p1 = test_hash(0x01);
    let p2 = test_hash(0x02);
    let excluded = HashSet::new();
    let bottoms = HashSet::new();
    assert_eq!(one_relevant_parent(&[p1, p2], &excluded, &bottoms), None);
}

#[test]
fn rl15_rewrite_through_treesame() {
    let r = test_hash(0x01);
    let a = test_hash(0x02);
    let b = test_hash(0x03);
    let mut parents: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::new();
    parents.insert(r, Vec::new());
    parents.insert(a, vec![r]);
    parents.insert(b, vec![a]);
    let excluded = HashSet::new();
    let bottoms = HashSet::new();
    let treesame = HashSet::from([a, b]);
    let rewritten = rewrite_commit_parents(&[b], &excluded, &bottoms, &treesame, |id| {
        parents.get(id).map(Vec::as_slice).unwrap_or(&[])
    });
    assert_eq!(rewritten, vec![r]);
}

#[test]
fn rl16_bottoms_not_closure() {
    let b = test_hash(0x02);
    let c = test_hash(0x03);
    let xbc_id = test_hash(0x04);
    let xcb_id = test_hash(0x05);

    let mut xbc = test_commit(xbc_id, 4);
    xbc.parent_commit_ids = vec![b, c];

    let bottoms = HashSet::from([xcb_id]);
    let mut budget = ObjectWalkBudget::default();
    let (kept, dropped) =
        filter_commits_by_ancestry_path(vec![xbc], &bottoms, &ShallowSet::default(), &mut budget)
            .expect("ancestry-path filter should succeed");
    assert!(kept.is_empty());
    assert_eq!(dropped, vec![xbc_id]);
}

#[test]
fn rl17_z_rejects_bitmap() {
    let args = RevListArgs::try_parse_from(["rev-list", "-z", "--use-bitmap-index", "HEAD"])
        .expect("parse -z --use-bitmap-index");
    let err = validate_nul_terminated_combinations(&args)
        .expect_err("-z with --use-bitmap-index must be rejected");
    assert_eq!(err.message(), "-z option used with unsupported option");
}

#[test]
fn rl20_unpacked_accepted() {
    let args = RevListArgs::try_parse_from(["rev-list", "--objects", "--unpacked", "HEAD"])
        .expect("parse --unpacked");
    assert!(args.unpacked);
    classify_unsupported_options(&args).expect("--unpacked is now supported");
}

#[test]
fn plm03_human_bytes_matches_git_strbuf_humanise() {
    assert_eq!(human_bytes(0), "0 bytes");
    assert_eq!(human_bytes(1), "1 byte");
    assert_eq!(human_bytes(167), "167 bytes");
    assert_eq!(human_bytes(1023), "1023 bytes");
    assert_eq!(human_bytes(1024), "1.00 KiB");
    assert_eq!(human_bytes(1248), "1.22 KiB");
    assert_eq!(human_bytes(10188), "9.95 KiB");
    assert_eq!(human_bytes(107754), "105.23 KiB");
    assert_eq!(human_bytes(1107611), "1.06 MiB");
    assert_eq!(human_bytes(1u64 << 30), "1.00 GiB");
}

#[test]
fn plm03_sparse_oid_filter_spec_and_patterns() {
    assert_eq!(
        parse_filter_spec("sparse:oid=HEAD:patterns").expect("parse sparse:oid"),
        ObjectFilterSpec::SparseOid("HEAD:patterns".to_string())
    );
    assert!(parse_filter_spec("sparse:oid=").is_err());

    let p1 = CompiledSparsePatterns::parse(b"sub/\n!sub/c.txt\n");
    assert!(!p1.allows_blob_path("a.txt"));
    assert!(!p1.allows_blob_path("sub/c.txt"));
    assert!(p1.allows_blob_path("sub/d.md"));
    assert!(p1.allows_blob_path("sub/deep/e.txt"));

    let p2 = CompiledSparsePatterns::parse(b"/*\n!/*/\n/sub/\n");
    assert!(p2.allows_blob_path("a.txt"));
    assert!(p2.allows_blob_path("sub/c.txt"));
    assert!(!p2.allows_blob_path("other/x.txt"));

    let p3 = CompiledSparsePatterns::parse(b"**/deep/**\n");
    assert!(!p3.allows_blob_path("sub/c.txt"));
    assert!(p3.allows_blob_path("sub/deep/e.txt"));
}

#[test]
fn plm03_missing_info_formatting_lf_and_nul() {
    use super::rev_list_output::{format_missing_info_lf, format_missing_info_nul};

    let info_spaced = RevListMissingInfo {
        oid: "deadbeef".to_string(),
        path: Some("sub/b c.txt".to_string()),
        object_type: Some("blob".to_string()),
    };
    assert_eq!(
        format_missing_info_lf(&info_spaced),
        "?deadbeef path=\"sub/b c.txt\" type=blob"
    );
    assert_eq!(
        format_missing_info_nul(&info_spaced),
        b"deadbeef\0missing=yes\0path=sub/b c.txt\0type=blob\0"
    );

    let info_root = RevListMissingInfo {
        oid: "cafebabe".to_string(),
        path: None,
        object_type: Some("tree".to_string()),
    };
    assert_eq!(format_missing_info_lf(&info_root), "?cafebabe type=tree");
    assert_eq!(
        format_missing_info_nul(&info_root),
        b"cafebabe\0missing=yes\0type=tree\0"
    );
}

#[test]
fn plm03_t6102_blob_entry_pointing_to_tree_and_tag_type_mismatch() {
    let real_tree_id = test_hash(0x81);
    let broken_tree_id = test_hash(0x82);
    let commit_id = test_hash(0x83);
    let blob_id = test_hash(0x84);
    let tag_id = test_hash(0x85);

    let mut source = MockObjectWalkSource::new();
    source.trees.insert(
        real_tree_id,
        Tree {
            id: real_tree_id,
            tree_items: Vec::new(),
        },
    );
    source.trees.insert(
        broken_tree_id,
        Tree {
            id: broken_tree_id,
            tree_items: vec![TreeItem::new(
                TreeItemMode::Blob,
                real_tree_id,
                "fake_blob".to_string(),
            )],
        },
    );
    let mut commit = test_commit(commit_id, 10);
    commit.tree_id = broken_tree_id;
    source.commits.insert(commit_id, commit.clone());

    let selected = vec![RevListSelectedCommit {
        commit,
        side: None,
        cherry_equivalent: false,
    }];
    let err = match collect_rev_list_events(
        &source,
        &selected,
        &ObjectWalkOptions {
            excluded_commits: &HashSet::new(),
            pending_objects: &[],
            uninteresting_objects: &[],
            provided_commits: &HashSet::new(),
            pathspecs: &[],
            in_commit_order: false,
            filter: &ObjectFilter::default(),
            filter_provided_objects: false,
            filter_print_omitted: false,
        },
    ) {
        Ok(_) => panic!("blob entry pointing to tree must fail"),
        Err(err) => err,
    };
    assert!(
        err.message()
            .contains(&format!("{real_tree_id} is not a blob")),
        "unexpected error: {}",
        err.message()
    );

    // Tag declaring `type commit` pointing to a blob fails with `is not a commit`.
    source.blobs.insert(blob_id, b"hello".to_vec());
    let tag = git_internal::internal::object::tag::Tag::new(
        blob_id,
        git_internal::internal::object::types::ObjectType::Commit,
        "badtag".to_string(),
        git_internal::internal::object::signature::Signature::new(
            git_internal::internal::object::signature::SignatureType::Tagger,
            "Tester".to_string(),
            "tester@example.com".to_string(),
        ),
        "bad".to_string(),
    );
    source.tags.insert(tag_id, tag);
    let mut budget = ObjectWalkBudget::default();
    let tag_err = peel_object_endpoint_with_budget(&source, tag_id, "badtag", &mut budget)
        .expect_err("tag target type mismatch must fail");
    assert!(
        tag_err
            .message()
            .contains(&format!("{blob_id} is not a commit")),
        "unexpected tag error: {}",
        tag_err.message()
    );
}

#[test]
fn plm03_ref_is_hidden_in_namespace() {
    let ns = git_namespace_prefix("foo").expect("namespace prefix");
    assert_eq!(ns, "refs/namespaces/foo/");
    let rules = vec![
        "refs/heads/secret".to_string(),
        "^refs/hidden".to_string(),
        "!refs/heads/secret/public".to_string(),
    ];
    assert!(ref_is_hidden_in_namespace(
        "refs/namespaces/foo/refs/heads/secret/x",
        &rules,
        Some(&ns)
    ));
    assert!(!ref_is_hidden_in_namespace(
        "refs/namespaces/foo/refs/heads/secret/public",
        &rules,
        Some(&ns)
    ));
    assert!(ref_is_hidden_in_namespace(
        "refs/hidden/one",
        &rules,
        Some(&ns)
    ));
    assert!(!ref_is_hidden_in_namespace(
        "refs/heads/secret",
        &rules,
        Some(&ns)
    ));
}

#[test]
fn plm03_topo_order_does_not_interleave_branches() {
    let c0 = test_hash(0x90);
    let s1 = test_hash(0x91);
    let m1 = test_hash(0x92);
    let s2 = test_hash(0x93);
    let mg = test_hash(0x94);

    let c0_c = test_commit(c0, 1000);
    let mut s1_c = test_commit(s1, 1010);
    s1_c.parent_commit_ids = vec![c0];
    let mut m1_c = test_commit(m1, 1020);
    m1_c.parent_commit_ids = vec![c0];
    let mut s2_c = test_commit(s2, 1030);
    s2_c.parent_commit_ids = vec![s1];
    let mut mg_c = test_commit(mg, 1040);
    mg_c.parent_commit_ids = vec![m1, s2];

    let mut date_sorted = vec![mg_c, s2_c, m1_c, s1_c, c0_c];
    sort_rev_list_commits(&mut date_sorted);
    let topo = sort_rev_list_commits_topo(date_sorted, &ShallowSet::default());
    let ids: Vec<ObjectHash> = topo.into_iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![mg, s2, s1, m1, c0]);
}
