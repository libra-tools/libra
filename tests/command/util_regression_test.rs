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
