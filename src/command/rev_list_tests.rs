use std::ffi::OsString;

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::object::{
        commit::Commit,
        signature::{Signature, SignatureType},
    },
};

use super::{
    ParentCountFilter, RevListArgs, RevListInputItem, RevListObject, RevProbeResult,
    classify_rev_list_items, commit_matches_message, commit_matches_parent_count,
    format_rev_list_object, format_rev_list_object_nul, indent_commit_message, parent_count_filter,
    parse_rev_list_count, resolve_rev_list_counts, rev_list_message_filter, sort_rev_list_commits,
    validate_disk_usage_format, wildmatch,
};
use crate::command::rev_list_input::scan_rev_list_inputs;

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
