//! Thin root-crate wrapper around `crates/libra-cloud` (`MEM16-05`).
//!
//! Preserves the exact original public API surface of `libra::command::cloud`
//! without leaking cross-crate seam types (`WorktreeRestoreFn` /
//! `WorktreeRestoreFuture` / `execute*_with_worktree_restore`), and passes
//! `crate::command::restore::execute_checked` explicitly into cloud restore.

pub use libra_cloud::{
    AgentCaptureSyncOutcome, CLOUD_EXAMPLES, ClaudeLegacyReasoningMirrorRef, CloudArgs,
    CloudCommand, CloudSyncContext, CloudSyncProgress, CloudSyncReport, ConsoleCloudSyncProgress,
    DEFAULT_SELF_MANAGED_BATCH_SIZE, MetadataSyncOutcome, RestoreArgs, StatusArgs, SyncArgs,
    claude_legacy_reasoning_mirror_refs, managed_delete, managed_restore, managed_snapshot,
    managed_sync, validate_cli_args, validate_cli_args_with_restore_host,
};
pub(crate) use libra_cloud::{CloudBackupConfiguration, cloud_backup_configuration};

use crate::{
    command::restore::{self as restore_cmd, RestoreArgs as RestoreWorktreeArgs},
    utils::{error::CliResult, output::OutputConfig},
};

fn restore_worktree_from_head() -> libra_cloud::WorktreeRestoreFuture {
    Box::pin(async {
        let restore_args = RestoreWorktreeArgs {
            overlay: false,
            no_overlay: false,
            ours: false,
            theirs: false,
            ignore_unmerged: false,
            merge: false,
            conflict: None,
            pathspec: vec![".".to_string()], // restore everything
            source: Some("HEAD".to_string()),
            worktree: true,
            staged: true,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            no_progress: false,
        };
        restore_cmd::execute_checked(restore_args).await
    })
}

pub async fn execute(args: CloudArgs) -> CliResult<()> {
    libra_cloud::execute_with_worktree_restore(args, Some(restore_worktree_from_head)).await
}

pub async fn execute_safe(args: CloudArgs, output: &OutputConfig) -> CliResult<()> {
    libra_cloud::execute_safe_with_worktree_restore(args, output, Some(restore_worktree_from_head))
        .await
}

#[cfg(all(test, feature = "storage-redb"))]
mod tests {
    use git_internal::{
        hash::ObjectHash,
        internal::{
            index::Index,
            object::{
                ObjectTrait,
                blob::Blob,
                commit::Commit,
                signature::{Signature, SignatureType},
                tree::{Tree, TreeItem, TreeItemMode},
                types::ObjectType,
            },
        },
    };
    use serial_test::serial;

    use super::*;
    use crate::{
        internal::{branch::Branch, head::Head, worktree_scope::WorktreeScope},
        storage::runtime::{init_redb_repository_storage, open_git_store_read_write},
        utils::{
            path,
            storage::{Storage, local::LocalStorage},
            test::ChangeDirGuard,
            util,
        },
    };

    #[tokio::test]
    #[serial(cwd, env)]
    async fn redb_worktree_restore_callback_restores_file_and_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _cwd = ChangeDirGuard::new(dir.path());
        let storage = dir.path().join(util::ROOT_DIR);
        std::fs::create_dir_all(storage.join("objects/pack")).expect("create objects/pack");
        std::fs::create_dir_all(storage.join("objects/info")).expect("create objects/info");

        init_redb_repository_storage(&storage)
            .await
            .expect("init redb storage");
        util::reset_objects_storage_cache_for_path(&storage.join("objects"));

        let local_storage = LocalStorage::open_no_create(storage.join("objects"));
        let blob = Blob::from_content("restored from redb cloud snapshot\n");
        let blob_data = blob.to_data().expect("blob data");
        local_storage
            .put(&blob.id, &blob_data, ObjectType::Blob)
            .await
            .expect("put blob");

        let tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "hello.txt".to_string(),
        )])
        .expect("build tree");
        let tree_data = tree.to_data().expect("tree data");
        local_storage
            .put(&tree.id, &tree_data, ObjectType::Tree)
            .await
            .expect("put tree");

        let author = Signature::new(
            SignatureType::Author,
            "Libra Test".to_string(),
            "test@example.com".to_string(),
        );
        let committer = Signature::new(
            SignatureType::Committer,
            "Libra Test".to_string(),
            "test@example.com".to_string(),
        );
        let commit = Commit::new(
            author,
            committer,
            tree.id,
            Vec::<ObjectHash>::new(),
            "initial redb commit",
        );
        let commit_data = commit.to_data().expect("commit data");
        local_storage
            .put(&commit.id, &commit_data, ObjectType::Commit)
            .await
            .expect("put commit");

        let git_store = open_git_store_read_write(&storage)
            .await
            .expect("open redb git store");
        Branch::update_branch_with_store(&*git_store, "main", &commit.id.to_string(), None)
            .await
            .expect("set main branch");
        Head::update_for_scope_result_with_store(
            &*git_store,
            Head::Branch("main".to_string()),
            None,
            &WorktreeScope::Main,
        )
        .await
        .expect("set HEAD");
        drop(git_store);

        assert!(
            !dir.path().join("hello.txt").exists(),
            "worktree file must not exist before callback"
        );
        restore_worktree_from_head()
            .await
            .expect("root worktree restore callback must succeed on Redb repo");

        let restored =
            std::fs::read_to_string(dir.path().join("hello.txt")).expect("read restored hello.txt");
        assert_eq!(restored, "restored from redb cloud snapshot\n");

        let index = Index::load(path::index()).expect("load restored index");
        assert!(
            index.tracked("hello.txt", 0),
            "restored worktree file must be tracked in index"
        );
    }
}
