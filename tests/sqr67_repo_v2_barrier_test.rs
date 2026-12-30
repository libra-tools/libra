#![cfg(feature = "storage-redb")]

use libra_core::storage::{
    DatabaseRole, StorageBackendError,
    meta::{
        MetaSchemaRecord, RepositoryMetaVersion, begin_checked_read, init_meta_schema,
        validate_meta_schema,
    },
};

#[test]
fn sqr67_exact_pairs_and_tombstones() {
    assert!(MetaSchemaRecord::current_for(DatabaseRole::WorktreeConfig).is_err());
    for (role, code) in [
        (DatabaseRole::Repository, "LBR-IO-001"),
        (DatabaseRole::GlobalConfig, "LBR-CONFIG-001"),
        (DatabaseRole::SystemConfig, "LBR-CONFIG-001"),
        (DatabaseRole::Capture, "LBR-AGENT-048"),
    ] {
        let mut record = MetaSchemaRecord::current_for(role).unwrap();
        assert_eq!((record.format_version, record.min_reader_version), (1, 1));
        validate_meta_schema(&record, role).unwrap();
        for (format, min) in [
            (0, 1),
            (1, 0),
            (2, 1),
            (1, 2),
            (2, 2),
            (4, 4),
            (4, 1),
            (2, u32::MAX),
        ] {
            record.format_version = format;
            record.min_reader_version = min;
            assert_eq!(
                record.repository_version(),
                (role == DatabaseRole::Repository && (format, min) == (2, 2))
                    .then_some(RepositoryMetaVersion::V2)
            );
            let err = validate_meta_schema(&record, role).unwrap_err();
            if min == u32::MAX {
                assert!(matches!(
                    err,
                    StorageBackendError::RepositoryMigrated { .. }
                ));
            } else if min > 1 {
                assert_eq!(err.stable_code_str(), code);
                assert!(err.to_string().contains("install a newer Libra"));
            }
        }
    }
}

#[test]
fn sqr67_v1_read_does_not_promote() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("git.redb");
    let role = DatabaseRole::Repository;
    let db = redb::Database::create(&path).unwrap();
    let tx = db.begin_write().unwrap();
    init_meta_schema(&tx, role).unwrap();
    tx.commit().unwrap();
    drop(db);
    for _ in 0..2 {
        let db = redb::ReadOnlyDatabase::open(&path).unwrap();
        let tx = begin_checked_read(&db, role).unwrap();
        assert_eq!(
            libra_core::storage::meta::verify_meta_schema_read(&tx, role)
                .unwrap()
                .repository_version(),
            Some(RepositoryMetaVersion::V1)
        );
    }
}
