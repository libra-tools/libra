#![cfg(feature = "storage-redb")]

use std::path::Path;

use libra_core::storage::{
    RedbGitStore,
    codec::encode_versioned,
    git_store::redb::{GIT_SEQ_CODEC_VERSION, GIT_SEQ_TABLE},
    manifest::resolve_redb_generation_paths,
};
use redb::ReadableTable;

use crate::command::{
    assert_cli_success, configure_identity_via_cli, run_libra_command, run_libra_command_with_env,
};

fn snapshot(repo: &Path) -> [Vec<u8>; 3] {
    [
        &["rev-parse", "HEAD"][..],
        &["show-ref"],
        &["reflog", "show"],
    ]
    .map(|args| {
        let output = run_libra_command(args, repo);
        assert_cli_success(&output, args[0]);
        assert!(!output.stdout.is_empty(), "{args:?}");
        output.stdout
    })
}

#[test]
fn sqr443_cli_update_ref_exhaustion_preserves_repository() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let init = run_libra_command_with_env(&["init"], repo, &[("LIBRA_STORAGE_BACKEND", "redb")]);
    assert_cli_success(&init, "init Redb repository");
    configure_identity_via_cli(repo);
    let commit = run_libra_command(
        &["commit", "--allow-empty", "--no-gpg-sign", "-m", "base"],
        repo,
    );
    assert_cli_success(&commit, "create initial commit");
    let head = run_libra_command(&["rev-parse", "HEAD"], repo);
    assert_cli_success(&head, "resolve initial commit");
    let oid = std::str::from_utf8(&head.stdout).unwrap().trim();
    let control = run_libra_command(&["update-ref", "refs/heads/control", oid], repo);
    assert_cli_success(&control, "update-ref with available reflog capacity");

    let path = resolve_redb_generation_paths(&repo.join(".libra"))
        .unwrap()
        .unwrap()
        .git_db_path;
    // GitSequenceValue is a single postcard u64 field in schema v1.
    let ceiling = encode_versioned(GIT_SEQ_CODEC_VERSION, &(i64::MAX as u64)).unwrap();
    {
        let store = RedbGitStore::open_read_write(&path).unwrap();
        let tx = store.begin_checked_write_tx().unwrap();
        assert!(
            tx.open_table(GIT_SEQ_TABLE)
                .unwrap()
                .insert("reflog", ceiling.as_slice())
                .unwrap()
                .is_some()
        );
        tx.commit().unwrap();
    }
    let before = snapshot(repo);
    let failed = run_libra_command(&["update-ref", "refs/heads/overflow", oid], repo);
    assert_eq!(failed.status.code(), Some(128), "{failed:?}");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    // update-ref maps UpdateRefTxError::Storage to RepoStateInvalid.
    assert!(
        stderr.contains("LBR-REPO-003") && stderr.contains("reflog id exceeds i64 capacity"),
        "{stderr}"
    );
    assert_eq!(snapshot(repo), before);
    let store = RedbGitStore::open_read_only(path).unwrap();
    let tx = store.begin_checked_read_tx().unwrap();
    let seq = tx.open_table(GIT_SEQ_TABLE).unwrap();
    assert_eq!(
        seq.get("reflog").unwrap().unwrap().value(),
        ceiling.as_slice()
    );
}
