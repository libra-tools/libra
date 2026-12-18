//! Repository-wide MCP write quota gates (plan-20261019 MC-06 AC-47..53).

#![cfg(unix)]

use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use libra::internal::ai::mcp_server::session::{
    McpStoreSnapshot, inspect_mcp_store, seed_usage_for_test,
};
use serde_json::{Value, json};

fn isolated_command(args: &[&str], cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    command
}

fn run_libra(cwd: &Path, args: &[&str]) -> Output {
    let output = isolated_command(args, cwd).output().expect("run libra");
    assert!(
        output.status.success(),
        "libra {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_committed_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_libra(repo.path(), &["init"]);
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n")
        .expect("write .libraignore");
    std::fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

fn run_mcp_calls(
    cwd: &Path,
    actor: &str,
    extra_env: &[(&str, &str)],
    calls: &[Value],
) -> Vec<Value> {
    let mut body = String::from(concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    ));
    for call in calls {
        body.push_str(&call.to_string());
        body.push('\n');
    }
    let mut cmd = isolated_command(
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", actor],
        cwd,
    );
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(body.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait mcp");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8 stdout")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect()
}

fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })
}

fn snapshot(storage: &Path) -> McpStoreSnapshot {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(inspect_mcp_store(storage))
        .expect("inspect MCP store")
}

fn fill_quota_of_three(repo: &Path) -> Value {
    let env = &[("LIBRA_MCP_TEST_MAX_GROUPS", "3")];
    let fa = run_mcp_calls(
        repo,
        "a",
        env,
        &[
            tool_call(2, "libra_checkpoint_create", json!({"operation_id": "a-1"})),
            tool_call(3, "libra_checkpoint_create", json!({"operation_id": "a-2"})),
        ],
    );
    assert_eq!(fa[1]["result"]["isError"], false);
    assert_eq!(fa[2]["result"]["isError"], false);

    let fb = run_mcp_calls(
        repo,
        "b",
        env,
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "b-1"}),
        )],
    );
    assert_eq!(fb[1]["result"]["isError"], false);
    fa[1]["result"]["structuredContent"].clone()
}

#[test]
fn aggregate_quota_spans_actors() {
    let repo = init_committed_repo();
    let _ = fill_quota_of_three(repo.path());
    let fc = run_mcp_calls(
        repo.path(),
        "c",
        &[("LIBRA_MCP_TEST_MAX_GROUPS", "3")],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "c-1"}),
        )],
    );
    assert_eq!(fc[1]["result"]["isError"], true);
    assert_eq!(
        fc[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
}

#[test]
fn quota_reason_is_write_quota() {
    let repo = init_committed_repo();
    let _ = fill_quota_of_three(repo.path());
    let fc = run_mcp_calls(
        repo.path(),
        "c",
        &[("LIBRA_MCP_TEST_MAX_GROUPS", "3")],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "c-1"}),
        )],
    );
    assert_eq!(
        fc[1]["result"]["structuredContent"]["reason"],
        "write_quota"
    );
}

#[test]
fn replay_at_quota_returns_original() {
    let repo = init_committed_repo();
    let original = fill_quota_of_three(repo.path());
    let replay = run_mcp_calls(
        repo.path(),
        "a",
        &[("LIBRA_MCP_TEST_MAX_GROUPS", "3")],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "a-1"}),
        )],
    );
    assert_eq!(replay[1]["result"]["isError"], false);
    assert_eq!(replay[1]["result"]["structuredContent"], original);
}

#[test]
fn refused_write_adds_no_rows() {
    let repo = init_committed_repo();
    let _ = fill_quota_of_three(repo.path());
    let storage = repo.path().join(".libra");
    let before = snapshot(&storage);
    let before_ws = workspace_record_count(&storage);

    let fc = run_mcp_calls(
        repo.path(),
        "c",
        &[("LIBRA_MCP_TEST_MAX_GROUPS", "3")],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "c-refused"}),
        )],
    );
    assert_eq!(fc[1]["result"]["isError"], true);

    let after = snapshot(&storage);
    let after_ws = workspace_record_count(&storage);
    assert_eq!(before.sessions.len(), after.sessions.len());
    assert_eq!(before.operations.len(), after.operations.len());
    assert_eq!(before.checkpoints.len(), after.checkpoints.len());
    assert_eq!(before.links.len(), after.links.len());
    assert_eq!(before.intents.len(), after.intents.len());
    assert_eq!(before.usage, after.usage);
    assert_eq!(before_ws, after_ws);
}

fn workspace_record_count(storage: &Path) -> usize {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        match libra::storage::runtime::detect_repo_backend(storage).expect("detect backend") {
            libra::storage::StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    let store = libra::storage::runtime::open_git_state_store_read_only(storage)
                        .await
                        .expect("open git state store");
                    let repo_id =
                        libra::internal::ai::mcp_server::stdio::repository_id_for_storage(storage)
                            .await;
                    store
                        .list_workspace_records(&repo_id, None)
                        .await
                        .expect("list workspace records")
                        .len()
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    0
                }
            }
            libra::storage::StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
                    let db_path = storage.join(libra::utils::util::DATABASE);
                    let conn = libra::internal::db::open_database_without_migrations(&db_path)
                        .await
                        .expect("open sqlite db");
                    let row = conn
                        .query_one_raw(Statement::from_string(
                            DatabaseBackend::Sqlite,
                            "SELECT COUNT(*) AS n FROM workspace_record",
                        ))
                        .await
                        .expect("count workspace_record")
                        .expect("count row");
                    row.try_get::<i64>("", "n").unwrap_or(0) as usize
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    0
                }
            }
        }
    })
}

#[test]
fn byte_quota_reserves_result_bound() {
    let repo = init_committed_repo();
    // Create one checkpoint first to measure current usage and request size.
    let _ = run_mcp_calls(
        repo.path(),
        "wb",
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-1"}),
        )],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let current_bytes = snap.usage.expect("usage").payload_bytes;
    let req_bytes = snap.intents[0].request_json.len() as i64;
    // Set byte quota to current + req_bytes + 100 KiB (less than the mandatory
    // 256 KiB result reservation).
    let tight_limit = (current_bytes + req_bytes + 100 * 1024).to_string();
    let f2 = run_mcp_calls(
        repo.path(),
        "wb",
        &[("LIBRA_MCP_TEST_MAX_PAYLOAD_BYTES", &tight_limit)],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-2"}),
        )],
    );
    assert_eq!(f2[1]["result"]["isError"], true, "resp={}", f2[1]);
    assert_eq!(
        f2[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    assert_eq!(
        f2[1]["result"]["structuredContent"]["reason"],
        "write_quota"
    );
}

#[test]
fn quota_check_reads_single_counter_row() {
    let repo = init_committed_repo();
    let storage = repo.path().join(".libra");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(seed_usage_for_test(&storage, 10_000, 1024 * 1024))
        .expect("seed 10000 groups");

    let counter_file = repo.path().join("quota-read-rows.txt");
    let counter_str = counter_file.to_str().expect("utf8 path");
    let frames = run_mcp_calls(
        repo.path(),
        "wb",
        &[("LIBRA_MCP_TEST_QUOTA_READ_ROWS_FILE", counter_str)],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-over-10k"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    let rows_read: usize = std::fs::read_to_string(&counter_file)
        .expect("counter file written")
        .trim()
        .parse()
        .expect("numeric row count");
    assert_eq!(rows_read, 1);
}

#[test]
fn failed_groups_count_toward_quota() {
    let repo = init_committed_repo();
    let wrong_head = "0".repeat(40);
    let env = &[("LIBRA_MCP_TEST_MAX_GROUPS", "3")];
    for idx in 1..=3 {
        let f = run_mcp_calls(
            repo.path(),
            "wb",
            env,
            &[tool_call(
                2,
                "libra_test_repo_write",
                json!({
                    "operation_id": format!("fail-{idx}"),
                    "expected_head": wrong_head,
                }),
            )],
        );
        assert_eq!(f[1]["result"]["isError"], true);
        assert_eq!(
            f[1]["result"]["structuredContent"]["stable_code"], "LBR-AGENT-038",
            "attempt {idx} must fail with stale fence: {}",
            f[1]
        );
    }

    let fourth = run_mcp_calls(
        repo.path(),
        "wb",
        env,
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-4th"}),
        )],
    );
    assert_eq!(fourth[1]["result"]["isError"], true);
    assert_eq!(
        fourth[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    assert_eq!(
        fourth[1]["result"]["structuredContent"]["reason"],
        "write_quota"
    );
}

#[test]
fn corrupt_or_negative_usage_row_fails_closed() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");

    // 1. Negative quota counters must fail closed across BOTH SQLite and Redb
    //    without admitting the write or modifying usage/operations.
    for (bad_groups, bad_bytes, label) in [
        (-5i64, 0i64, "negative groups"),
        (0i64, -128i64, "negative payload_bytes"),
    ] {
        let repo = init_committed_repo();
        let storage = repo.path().join(".libra");
        rt.block_on(seed_usage_for_test(&storage, bad_groups, bad_bytes))
            .expect("seed negative usage");

        let frames = run_mcp_calls(
            repo.path(),
            "wb",
            &[],
            &[tool_call(
                2,
                "libra_checkpoint_create",
                json!({"operation_id": "op-neg-usage"}),
            )],
        );
        assert_eq!(
            frames[1]["result"]["isError"], true,
            "{label} must fail closed: {}",
            frames[1]
        );
        assert!(
            rt.block_on(inspect_mcp_store(&storage)).is_err(),
            "{label}: inspect_mcp_store must also fail closed on negative counters"
        );
        // Verify a second call still fails closed (usage was NOT overwritten/reset to 1).
        let frames2 = run_mcp_calls(
            repo.path(),
            "wb",
            &[],
            &[tool_call(
                2,
                "libra_checkpoint_create",
                json!({"operation_id": "op-neg-usage-2"}),
            )],
        );
        assert_eq!(
            frames2[1]["result"]["isError"], true,
            "{label} second attempt must still fail closed: {}",
            frames2[1]
        );
    }

    // 2. Backend-specific corruption of `agent_mcp_usage` (non-integer text in SQLite,
    //    invalid JSON bytes in Redb) must fail closed without admitting or mutating rows.
    let repo = init_committed_repo();
    let storage = repo.path().join(".libra");
    let backend = libra::storage::runtime::detect_repo_backend(&storage).expect("detect backend");
    match backend {
        libra::storage::StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

                for (sql, label) in [
                    (
                        "INSERT INTO agent_mcp_usage (id, groups, payload_bytes) VALUES (1, 'corrupt', 0) \
                         ON CONFLICT(id) DO UPDATE SET groups = excluded.groups, payload_bytes = excluded.payload_bytes",
                        "text groups",
                    ),
                    (
                        "INSERT INTO agent_mcp_usage (id, groups, payload_bytes) VALUES (1, 0, 'not-an-int') \
                         ON CONFLICT(id) DO UPDATE SET groups = excluded.groups, payload_bytes = excluded.payload_bytes",
                        "text payload_bytes",
                    ),
                ] {
                    let corrupt_repo = init_committed_repo();
                    let corrupt_storage = corrupt_repo.path().join(".libra");
                    let db_path = corrupt_storage.join(libra::utils::util::DATABASE);
                    rt.block_on(async {
                        let conn = libra::internal::db::open_database_without_migrations(&db_path)
                            .await
                            .expect("open sqlite db");
                        conn.execute_raw(Statement::from_string(
                            DatabaseBackend::Sqlite,
                            sql.to_string(),
                        ))
                        .await
                        .expect("corrupt agent_mcp_usage");
                    });

                    let frames = run_mcp_calls(
                        corrupt_repo.path(),
                        "wb",
                        &[],
                        &[tool_call(
                            2,
                            "libra_checkpoint_create",
                            json!({"operation_id": "op-corrupt-sqlite"}),
                        )],
                    );
                    assert_eq!(
                        frames[1]["result"]["isError"], true,
                        "SQLite {label} must fail closed: {}",
                        frames[1]
                    );

                    // Verify zero operations/intents/checkpoints were inserted and the
                    // corrupted usage row was NOT incremented or overwritten.
                    rt.block_on(async {
                        let conn = libra::internal::db::open_database_without_migrations(&db_path)
                            .await
                            .expect("reopen sqlite db");
                        for tbl in [
                            "agent_mcp_operation",
                            "agent_mcp_intent",
                            "agent_mcp_checkpoint",
                        ] {
                            let row = conn
                                .query_one_raw(Statement::from_string(
                                    DatabaseBackend::Sqlite,
                                    format!("SELECT COUNT(*) AS n FROM {tbl}"),
                                ))
                                .await
                                .expect("count rows")
                                .expect("count row");
                            let n = row.try_get::<i64>("", "n").expect("decode count");
                            assert_eq!(n, 0, "SQLite {label}: {tbl} must remain empty");
                        }
                        let usage_row = conn
                            .query_one_raw(Statement::from_string(
                                DatabaseBackend::Sqlite,
                                "SELECT typeof(groups) AS gt, typeof(payload_bytes) AS bt FROM agent_mcp_usage WHERE id = 1"
                                    .to_string(),
                            ))
                            .await
                            .expect("query usage types")
                            .expect("usage row exists");
                        let gt = usage_row.try_get::<String>("", "gt").expect("gt");
                        let bt = usage_row.try_get::<String>("", "bt").expect("bt");
                        assert!(
                            gt != "integer" || bt != "integer",
                            "SQLite {label}: corrupt usage row must not have been overwritten with integer counters"
                        );
                    });
                }
            }
        }
        libra::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                use std::time::Duration;

                use libra::{
                    internal::db::schema::DatabaseRole,
                    storage::{
                        RedbRepairContext,
                        opener::{begin_write_bounded_blocking, open_redb_writable},
                    },
                };

                // First seed so store.redb exists with valid schema.
                rt.block_on(seed_usage_for_test(&storage, 1, 100))
                    .expect("seed initial redb usage");
                let mcp_db_path = storage.join("mcp").join("store.redb");
                let db = open_redb_writable(
                    &mcp_db_path,
                    DatabaseRole::Repository,
                    RedbRepairContext::WriteCommand,
                )
                .expect("open store.redb");
                let wtx = begin_write_bounded_blocking(
                    &db,
                    DatabaseRole::Repository,
                    Duration::from_secs(5),
                )
                .expect("begin write");
                {
                    const MCP_USAGE: redb::TableDefinition<u8, &[u8]> =
                        redb::TableDefinition::new("agent_mcp_usage");
                    let mut tbl = wtx.open_table(MCP_USAGE).expect("open usage table");
                    tbl.insert(1u8, b"{not-valid-json".as_slice())
                        .expect("corrupt usage entry");
                }
                wtx.commit().expect("commit corrupt redb usage");
                drop(db);

                let frames = run_mcp_calls(
                    repo.path(),
                    "wb",
                    &[],
                    &[tool_call(
                        2,
                        "libra_checkpoint_create",
                        json!({"operation_id": "op-corrupt-redb"}),
                    )],
                );
                assert_eq!(
                    frames[1]["result"]["isError"], true,
                    "Redb corrupt usage JSON must fail closed: {}",
                    frames[1]
                );
                assert!(
                    rt.block_on(inspect_mcp_store(&storage)).is_err(),
                    "Redb inspect_mcp_store must fail closed on corrupt usage JSON"
                );
            }
        }
    }
}
