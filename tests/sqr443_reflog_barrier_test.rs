#![cfg(feature = "storage-redb")]

use git_internal::hash::HashKind;
use libra_core::storage::{
    codec::{decode_versioned, encode_versioned},
    git_store::{
        FencedCommitRequest, FencedExpectedHeadRef, FencedExpectedParent, GitStore, RedbGitStore,
        RefCasBatchOp, RefCasOutcome, RefKey, RefTarget, ReflogWrite, RenameBranchRequest,
        UpdateRefBatchCommand, UpdateRefBatchOp, UpdateRefBatchRequest, UpdateRefBatchTarget,
        UpdateRefLogMeta,
        redb::{GIT_SEQ_CODEC_VERSION, GIT_SEQ_TABLE},
    },
};
use redb::ReadableTable;

fn creation(name: &str) -> RefCasBatchOp {
    RefCasBatchOp {
        key: RefKey::LocalBranch { name: name.into() },
        expected: None,
        new_target: Some(RefTarget::Direct("1".repeat(40))),
        reflogs: vec![ReflogWrite {
            ref_name: format!("refs/heads/{name}"),
            old_oid: "0".repeat(40),
            new_oid: "1".repeat(40),
            timestamp: 1700000000,
            committer_name: "Tester".into(),
            committer_email: "tester@example.org".into(),
            action: "update-ref".into(),
            message: "create".into(),
            worktree_id: None,
        }],
    }
}

#[tokio::test]
async fn sqr443_atomic_boundary_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = libra_core::storage::runtime::init_redb_repository_storage(dir.path())
        .await
        .unwrap()
        .git_db_path;
    seed_last_available(&path);
    let a = creation("alpha");
    let b = creation("beta");
    {
        let store = RedbGitStore::open_read_write(&path).unwrap();
        let err = store
            .update_refs_cas_batch_atomic(&[a.clone(), b.clone()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reflog id exceeds i64"));
    }
    {
        let store = RedbGitStore::open_read_write(&path).unwrap();
        assert!(store.list_all_reflogs().await.unwrap().is_empty());
        assert_eq!(store.get_ref(&a.key).await.unwrap(), None);
        let outcome = store
            .update_ref_cas(&a.key, None, a.new_target.as_ref(), &a.reflogs)
            .await
            .unwrap();
        assert!(matches!(outcome, RefCasOutcome::Applied { .. }));
        let err = store
            .update_ref_cas(&b.key, None, b.new_target.as_ref(), &b.reflogs)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reflog id exceeds i64"));
        let head = RefKey::LocalHead { worktree_id: None };
        store
            .update_ref_cas(&head, None, Some(&RefTarget::Symbolic("beta".into())), &[])
            .await
            .unwrap();
        let meta = UpdateRefLogMeta {
            committer_name: Some("Tester".into()),
            committer_email: Some("tester@example.org".into()),
            timestamp: 1700000001,
            action: "update-ref".into(),
            message: "boundary".into(),
        };
        let rename = RenameBranchRequest {
            old_name: "alpha".into(),
            new_name: "gamma".into(),
            force: false,
            current_worktree_id: None,
            append_reflog: creation("gamma").reflogs.remove(0),
        };
        let batch = UpdateRefBatchRequest {
            worktree_id: None,
            hash_kind: HashKind::Sha1,
            reflog_meta: meta.clone(),
            commands: vec![UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::LocalBranch {
                    name: "gamma".into(),
                },
                op: UpdateRefBatchOp::Create {
                    new_oid: "2".repeat(40),
                },
                no_deref: false,
            }],
            notes_sync: vec![],
        };
        let commit = FencedCommitRequest {
            worktree_id: None,
            hash_kind: HashKind::Sha1,
            expected_head_ref: Some(FencedExpectedHeadRef::Branch("beta".into())),
            expected_parent: Some(FencedExpectedParent::Unborn),
            commit_id: "3".repeat(40),
            reflog_meta: meta,
        };
        for failure in [
            store.rename_local_branch_atomic(&rename).await.unwrap_err(),
            store
                .apply_update_ref_batch_atomic(&batch)
                .await
                .unwrap_err(),
            store
                .publish_commit_fenced_atomic(&commit)
                .await
                .unwrap_err(),
        ] {
            assert!(
                failure.to_string().contains("reflog id exceeds i64"),
                "{failure}"
            );
            assert_eq!(failure.stable_code_str(), "LBR-IO-001");
        }
    }
    {
        let store = RedbGitStore::open_read_only(&path).unwrap();
        assert_eq!(store.get_ref(&creation("gamma").key).await.unwrap(), None);
        assert_eq!(store.get_ref(&b.key).await.unwrap(), None);
        assert_eq!(store.get_ref(&a.key).await.unwrap(), a.new_target);
        let rows = store.list_all_reflogs().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, i64::MAX);
        assert_eq!(rows[0].ref_name, "refs/heads/alpha");
    }
    let store = RedbGitStore::open_read_only(&path).unwrap();
    let tx = store.begin_checked_read_tx().unwrap();
    let table = tx.open_table(GIT_SEQ_TABLE).unwrap();
    let raw = table.get("reflog").unwrap().unwrap();
    assert_eq!(
        decode_versioned::<u64>(raw.value(), GIT_SEQ_CODEC_VERSION).unwrap(),
        i64::MAX as u64
    );
}

fn seed_last_available(path: &std::path::Path) {
    let store = RedbGitStore::open_read_write(path).unwrap();
    let tx = store.begin_checked_write_tx().unwrap();
    let bytes = encode_versioned(GIT_SEQ_CODEC_VERSION, &(i64::MAX as u64 - 1)).unwrap();
    tx.open_table(GIT_SEQ_TABLE)
        .unwrap()
        .insert("reflog", bytes.as_slice())
        .unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
async fn sqr443_writers_compete_for_last_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = libra_core::storage::runtime::init_redb_repository_storage(dir.path())
        .await
        .unwrap()
        .git_db_path;
    seed_last_available(&path);
    let first = RedbGitStore::open_read_write(&path).unwrap();
    let second = RedbGitStore::open_read_write(&path).unwrap();
    let a = creation("one");
    let b = creation("two");
    let (left, right) = tokio::join!(
        first.update_ref_cas(&a.key, None, a.new_target.as_ref(), &a.reflogs),
        second.update_ref_cas(&b.key, None, b.new_target.as_ref(), &b.reflogs)
    );
    let (winner, loser, failure) = match (left, right) {
        (Ok(RefCasOutcome::Applied { .. }), Err(e)) => (a, b, e),
        (Err(e), Ok(RefCasOutcome::Applied { .. })) => (b, a, e),
        other => panic!("expected one successful allocation: {other:?}"),
    };
    assert!(
        failure.to_string().contains("reflog id exceeds i64"),
        "{failure}"
    );
    drop((first, second));
    let store = RedbGitStore::open_read_only(&path).unwrap();
    assert_eq!(store.get_ref(&winner.key).await.unwrap(), winner.new_target);
    assert_eq!(store.get_ref(&loser.key).await.unwrap(), None);
    let rows = store.list_all_reflogs().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, i64::MAX);
    assert_eq!(rows[0].ref_name, winner.reflogs[0].ref_name);
}
