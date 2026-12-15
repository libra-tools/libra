//! util remote-HEAD consumer error propagation (issues/541 URM-09).

#![cfg(feature = "storage-sqlite")]

use std::fs;

use sea_orm::{ConnectionTrait, Database, Statement};
use tempfile::tempdir;

use super::{assert_cli_success, run_libra_command_with_env};

fn sqlite_env<'a>() -> [(&'a str, &'a str); 1] {
    [("LIBRA_STORAGE_BACKEND", "sqlite")]
}

#[test]
fn urm09_remote_head_select_error_no_write() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    let env = sqlite_env();
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], p, &env),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &env),
        "name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "a@b.c"], p, &env),
        "email",
    );
    fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c"], p, &env),
        "commit",
    );

    let db_url = format!(
        "sqlite://{}?mode=rw",
        p.join(".libra").join("libra.db").display()
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(db_url);
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('HEAD', 'Head', 'not-an-oid', 'origin')".to_string(),
        ))
        .await
        .expect("insert corrupt remote HEAD");
        db.close().await.ok();
    });

    let before_refs = run_libra_command_with_env(
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        p,
        &env,
    );
    assert_cli_success(&before_refs, "snapshot refs");
    let before_reflog = run_libra_command_with_env(&["reflog", "show", "HEAD"], p, &env);
    assert_cli_success(&before_reflog, "snapshot reflog");
    let out = run_libra_command_with_env(&["rev-parse", "origin/HEAD"], p, &env);
    assert!(!out.status.success(), "corrupt remote HEAD must fail");
    let after_refs = run_libra_command_with_env(
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        p,
        &env,
    );
    let after_reflog = run_libra_command_with_env(&["reflog", "show", "HEAD"], p, &env);
    assert_eq!(after_refs.stdout, before_refs.stdout, "refs unchanged");
    assert_eq!(
        after_reflog.stdout, before_reflog.stdout,
        "reflog unchanged"
    );
}

// issues/541 URM-01: util remote HEAD lookup fails closed on SELECT error with zero writes.
#[test]
fn urm01_remote_head_select_failure() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    let env = sqlite_env();
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], p, &env),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &env),
        "name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "a@b.c"], p, &env),
        "email",
    );
    fs::write(p.join("a.txt"), "a\n").expect("write");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c", "--no-verify"], p, &env),
        "commit",
    );
    let oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &env).stdout,
    )
    .trim()
    .to_string();

    let url = format!(
        "sqlite://{}?mode=rw",
        p.join(".libra").join("libra.db").display()
    );
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let snapshot = || {
        let u = url.clone();
        rt.block_on(async move {
            let mut opts = sea_orm::ConnectOptions::new(u);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect");
            let refs = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, COALESCE(name,''), kind, COALESCE(\"commit\",''), COALESCE(remote,'') \
                     FROM reference_backing ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query refs");
            let logs = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, ref_name, old_oid, new_oid, action FROM reflog ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query reflogs");
            let refs_s: Vec<String> = refs
                .into_iter()
                .map(|r| {
                    format!(
                        "{}|{}|{}|{}|{}",
                        r.try_get_by_index::<i64>(0).unwrap_or_default(),
                        r.try_get_by_index::<String>(1).unwrap_or_default(),
                        r.try_get_by_index::<String>(2).unwrap_or_default(),
                        r.try_get_by_index::<String>(3).unwrap_or_default(),
                        r.try_get_by_index::<String>(4).unwrap_or_default()
                    )
                })
                .collect();
            let logs_s: Vec<String> = logs
                .into_iter()
                .map(|r| {
                    format!(
                        "{}|{}|{}|{}|{}",
                        r.try_get_by_index::<i64>(0).unwrap_or_default(),
                        r.try_get_by_index::<String>(1).unwrap_or_default(),
                        r.try_get_by_index::<String>(2).unwrap_or_default(),
                        r.try_get_by_index::<String>(3).unwrap_or_default(),
                        r.try_get_by_index::<String>(4).unwrap_or_default()
                    )
                })
                .collect();
            db.close().await.ok();
            (refs_s, logs_s)
        })
    };

    rt.block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url.clone());
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect");
        for sql in [
            format!(
                "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('refs/remotes/origin/main', 'Branch', '{oid}', 'origin')"
            ),
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('main', 'Head', NULL, 'origin')".to_string(),
            "ALTER TABLE reference RENAME TO reference_backing".to_string(),
            "CREATE VIEW reference AS \
             SELECT id, \
               CASE WHEN kind = 'Head' AND remote IS NOT NULL \
                 THEN CAST(abs(-9223372036854775808) AS TEXT) \
                 ELSE name END AS name, \
               kind, \"commit\", remote, worktree_id \
             FROM reference_backing"
                .to_string(),
        ] {
            db.execute_raw(Statement::from_string(sea_orm::DatabaseBackend::Sqlite, sql))
                .await
                .expect("exec fault setup sql");
        }
        db.close().await.ok();
    });

    let before = snapshot();
    let out = run_libra_command_with_env(&["rev-parse", "origin/HEAD"], p, &env);
    assert!(
        !out.status.success(),
        "rev-parse origin/HEAD must fail on remote HEAD SELECT error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "must not panic: {stderr}");
    assert_eq!(
        snapshot(),
        before,
        "util SELECT error must write zero refs/reflogs"
    );
}
