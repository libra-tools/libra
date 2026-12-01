//! `libra write-tree` — write the current index out as a (nested) tree object
//! and print its object id. Plumbing companion to `read-tree`.

use std::collections::BTreeSet;

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::Index,
        object::tree::{Tree, TreeItemMode},
    },
};
use serde::Serialize;

use crate::{
    command::{cherry_pick::unmerged_index_cli_error, load_object_raw},
    internal::tree_plumbing,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path, util,
    },
};

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const WRITE_TREE_EXAMPLES: &str = "\
EXAMPLES:
    libra write-tree              Write the index as a tree and print its object id
    libra write-tree --prefix=dir/ Write the tree object representing subdirectory `dir`
    libra write-tree --missing-ok Tolerate absent blob objects (Git parity)
    libra --json write-tree       Structured JSON output for agents";

/// Write the current index out as a tree object and print its object id.
#[derive(Parser, Debug)]
#[command(after_help = WRITE_TREE_EXAMPLES)]
pub struct WriteTreeArgs {
    /// Use this index file instead of `.libra/index` (a Libra flag standing
    /// in for Git's GIT_INDEX_FILE env). A missing file acts as an empty
    /// index (yielding the canonical empty tree).
    #[clap(long = "index-file", value_name = "PATH")]
    pub index_file: Option<String>,
    /// Tolerate index entries whose blob objects are absent from the object
    /// store (Git's `write-tree --missing-ok`): the tree is written with the
    /// recorded ids. Mistyped objects, unreadable objects, and missing
    /// subtree objects still fail closed.
    #[clap(long = "missing-ok")]
    pub missing_ok: bool,
    /// Write a tree object that represents a subdirectory `<prefix>` (Git's
    /// `write-tree --prefix=<prefix>/`).
    #[clap(long = "prefix", value_name = "PREFIX")]
    pub prefix: Option<String>,
}

#[derive(Debug, Serialize)]
struct WriteTreeOutput {
    tree: String,
}

pub async fn execute(args: WriteTreeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Writes `.libra/index` as a nested tree (preserving file
/// modes and the repository hash kind) and reports the root tree id. An empty
/// index yields the canonical empty tree.
pub async fn execute_safe(args: WriteTreeArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let index_path = args
        .index_file
        .clone()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(path::index);
    // GIT_INDEX_FILE parity: a missing scratch index is an EMPTY index (the
    // canonical empty tree), only for explicit --index-file targets.
    let index = if args.index_file.is_some() && !index_path.exists() {
        Index::new()
    } else {
        Index::load(&index_path).map_err(|error| {
            CliError::fatal(format!("failed to load index: {error}"))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?
    };

    // lore.md 2.4 / §C.11 W1: the plumbing route into history.
    // `commit` has its own guard, but `write-tree` → `commit-tree` →
    // `update-ref` reaches a published branch without ever passing through it —
    // and a materialized layer overlay's content lives OUTSIDE the repository,
    // so publishing it produces a commit the repository cannot reproduce. The
    // tree is where the index stops being local, so the guard belongs here too.
    crate::internal::layer::reject_layer_owned_entries(&index, "to write a tree")
        .await
        .map_err(|message| {
            CliError::fatal(message).with_stable_code(StableErrorCode::RepoStateInvalid)
        })?;

    if args.prefix.is_some() {
        let unmerged = collect_unmerged_paths(&index);
        if !unmerged.is_empty() {
            return Err(unmerged_index_cli_error(
                "cannot write tree with --prefix: index contains unmerged entries".to_string(),
                &unmerged,
            ));
        }
    }

    let root_tree = tree_plumbing::write_tree_from_index_with(&index, args.missing_ok)
        .map_err(map_tree_plumbing_error)?;

    let tree = match args.prefix.as_deref() {
        None | Some("") => root_tree,
        Some(raw_prefix) => resolve_prefix_tree(&index, root_tree, raw_prefix)?,
    };

    if output.is_json() {
        emit_json_data(
            "write-tree",
            &WriteTreeOutput {
                tree: tree.to_string(),
            },
            output,
        )
    } else {
        if !output.quiet {
            println!("{tree}");
        }
        Ok(())
    }
}

fn collect_unmerged_paths(index: &Index) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for stage in 1..=3 {
        for entry in index.tracked_entries(stage) {
            paths.insert(entry.name.clone());
        }
    }
    paths.into_iter().collect()
}

fn normalize_prefix(raw: &str) -> Option<Vec<&str>> {
    if raw.starts_with('/') {
        return None;
    }
    let components: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
    if components.is_empty() || components.iter().any(|&c| c == "." || c == "..") {
        return None;
    }
    Some(components)
}

fn prefix_not_found_error(raw_prefix: &str) -> CliError {
    CliError::fatal(format!("write-tree: prefix {raw_prefix} not found"))
        .with_stable_code(StableErrorCode::RepoStateInvalid)
}

fn resolve_prefix_tree(
    index: &Index,
    root_tree: ObjectHash,
    raw_prefix: &str,
) -> CliResult<ObjectHash> {
    let Some(components) = normalize_prefix(raw_prefix) else {
        return Err(prefix_not_found_error(raw_prefix));
    };

    let dir_prefix = format!("{}/", components.join("/"));
    let mut has_any = false;
    let mut has_non_ita = false;
    for entry in index.tracked_entries(0) {
        if entry.name.starts_with(&dir_prefix) {
            has_any = true;
            if !entry.flags.intent_to_add {
                has_non_ita = true;
            }
        }
    }
    if !has_any {
        return Err(prefix_not_found_error(raw_prefix));
    }

    if has_non_ita {
        descend_prefix_tree(root_tree, &components, load_object_raw::<Tree>)
    } else {
        tree_plumbing::write_tree_from_leaves(Vec::new()).map_err(map_tree_plumbing_error)
    }
}

fn descend_prefix_tree(
    root: ObjectHash,
    components: &[&str],
    load: impl Fn(&ObjectHash) -> Result<Tree, GitError>,
) -> Result<ObjectHash, CliError> {
    let prefix = components.join("/");
    let mut current = root;
    for &component in components {
        let tree = load(&current).map_err(|error| {
            CliError::fatal(format!(
                "failed to load tree {current} while resolving prefix '{prefix}': {error}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let next = tree
            .tree_items
            .iter()
            .find(|item| item.name == component && item.mode == TreeItemMode::Tree)
            .map(|item| item.id)
            .ok_or_else(|| {
                CliError::fatal(format!(
                    "missing subtree entry '{component}' in tree {current} while resolving prefix '{prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
        current = next;
    }
    Ok(current)
}

fn map_tree_plumbing_error(error: tree_plumbing::TreePlumbingError) -> CliError {
    let message = format!("failed to write tree from index: {error}");
    match error {
        tree_plumbing::TreePlumbingError::MissingOrUnreadableObject { .. }
        | tree_plumbing::TreePlumbingError::WrongObjectType { .. }
        | tree_plumbing::TreePlumbingError::UnsupportedMode { .. }
        | tree_plumbing::TreePlumbingError::NonUtf8Path(_) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint("run 'libra fsck' to inspect missing or mistyped index objects")
            .with_hint("restore the object or remove the bad index entry before writing the tree"),
        tree_plumbing::TreePlumbingError::Tree(_) => {
            CliError::fatal(message).with_stable_code(StableErrorCode::RepoCorrupt)
        }
        tree_plumbing::TreePlumbingError::Storage(_) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_hint("check filesystem permissions and repository object storage writability"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use git_internal::internal::object::tree::TreeItem;

    use super::*;

    #[test]
    fn issue1056_descend_missing_entry() {
        let root_id = ObjectHash::from_bytes(&[0x11; 20]).expect("root hash");
        let blob_id = ObjectHash::from_bytes(&[0x22; 20]).expect("blob hash");
        let root_tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob_id,
            "other".to_string(),
        )])
        .expect("construct root tree");
        let mut store = HashMap::new();
        store.insert(root_id, root_tree);

        let err = descend_prefix_tree(root_id, &["missing"], |id| {
            store
                .get(id)
                .cloned()
                .ok_or_else(|| GitError::ObjectNotFound(id.to_string()))
        })
        .expect_err("missing subtree entry must fail");
        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        let msg = err.to_string();
        assert!(
            msg.contains(&root_id.to_string()),
            "error should include tree id: {msg}"
        );
        assert!(
            msg.contains("missing"),
            "error should include prefix: {msg}"
        );
    }

    #[test]
    fn issue1056_descend_loader_error() {
        let root_id = ObjectHash::from_bytes(&[0x33; 20]).expect("root hash");
        let err = descend_prefix_tree(root_id, &["a", "b"], |id| {
            Err(GitError::ObjectNotFound(id.to_string()))
        })
        .expect_err("loader error must fail");
        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        let msg = err.to_string();
        assert!(
            msg.contains(&root_id.to_string()),
            "error should include tree id: {msg}"
        );
        assert!(msg.contains("a/b"), "error should include prefix: {msg}");
    }
}
