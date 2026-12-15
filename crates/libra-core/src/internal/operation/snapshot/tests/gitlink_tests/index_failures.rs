//! Symlinked index files must fail closed without following targets or
//! exposing unknown worktree boundaries.

#[cfg(unix)]
#[tokio::test]
async fn scan_with_a_dangling_index_symlink_skips_unknown_worktree_boundaries() {
    use super::{
        super::ScanError,
        fs,
        support::{NESTED, blob_oid, fixture},
    };

    // Given: an index entry is a dangling symlink; this is not the legitimate
    // absence of an index in an unborn repository.
    let fixture = fixture(false).await;
    let scope = &fixture.snapshotter.scope;
    let index = scope.gitdir.join("index");
    std::os::unix::fs::symlink("missing-index-target", &index).expect("dangling index symlink");
    assert!(
        fs::symlink_metadata(&index)
            .expect("index entry")
            .file_type()
            .is_symlink()
    );
    assert!(!index.try_exists().expect("missing target"));
    fs::create_dir_all(scope.worktree_root.join("vendor/sub")).expect("unknown gitlink directory");
    fs::write(scope.worktree_root.join("vendor/sub/inner.txt"), NESTED)
        .expect("unknown nested bytes");

    // When: the scanner attempts to establish opaque boundaries from the index.
    let error = fixture
        .snapshotter
        .scan_working_copy()
        .await
        .expect_err("dangling index symlink must fail closed");

    // Then: it rejects the symlink fail-closed and never reads or persists user files.
    assert!(
        matches!(error, ScanError::Index(ref msg) if msg.contains("symbolic-link")),
        "expected ScanError::Index mentioning symbolic-link, got: {error:?}"
    );
    assert!(!fixture.storage.exist(&blob_oid(NESTED)));
}

#[cfg(unix)]
#[tokio::test]
async fn scan_with_a_regular_index_symlink_fails_closed() {
    use super::{
        super::ScanError,
        Index, fs,
        support::{UNTRACKED, blob_oid, fixture},
    };

    // Given: `.libra/index` is a symlink pointing to a regular index file.
    let fixture = fixture(false).await;
    let scope = &fixture.snapshotter.scope;
    Index::new()
        .save(scope.gitdir.join("actual-index"))
        .expect("regular index target");
    std::os::unix::fs::symlink("actual-index", scope.gitdir.join("index")).expect("index symlink");
    fs::write(scope.worktree_root.join("untracked.txt"), UNTRACKED).expect("ordinary file");

    // When: the scanner attempts to read `.libra/index`.
    let error = fixture
        .snapshotter
        .scan_working_copy()
        .await
        .expect_err("symlink .libra/index must fail closed");

    // Then: symlinked index files are refused without following the target or scanning files.
    assert!(
        matches!(error, ScanError::Index(ref msg) if msg.contains("symbolic-link")),
        "expected ScanError::Index mentioning symbolic-link, got: {error:?}"
    );
    assert!(!fixture.storage.exist(&blob_oid(UNTRACKED)));
}
