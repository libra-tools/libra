//! Source-isolated bridge table routing gates (plan-20261019 MC-04).
//!
//! Proves that `BridgeSource::DeepseekHarness` (`agent_bridge_*`) and
//! `BridgeSource::Mcp` (`agent_mcp_*`) are strictly isolated across reads,
//! mutations, sessions, checkpoints, digests, workspace owners, and ingress.

use libra::{
    internal::{
        ai::agent_bridge::{
            ingress::{BridgeContext, BridgeSource, dispatch as dispatch_ingress},
            methods::dispatch as dispatch_read,
            mutations::dispatch as dispatch_mutation,
            protocol::{BridgeRequest, JSONRPC_VERSION},
            storage,
            workspace::dispatch as dispatch_workspace,
        },
        db::migration::run_builtin_migrations,
    },
    utils::test::{ChangeDirGuard, setup_with_new_libra_in},
};
use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
use serde_json::{Value, json};
use serial_test::serial;

const REPO_ID: &str = "repo-iso-1";

async fn isolated_repo_cwd() -> (tempfile::TempDir, ChangeDirGuard) {
    let repo = tempfile::tempdir().expect("source isolation repository");
    setup_with_new_libra_in(repo.path()).await;
    let cwd = ChangeDirGuard::new(repo.path());
    (repo, cwd)
}

async fn fresh_db() -> sea_orm::DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db).await.expect("apply migrations");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO config_kv (key, value, encrypted) VALUES ('libra.repoid', ?, 0)",
        [REPO_ID.into()],
    ))
    .await
    .expect("seed libra.repoid");
    db
}

fn harness_ctx(db: &sea_orm::DatabaseConnection) -> BridgeContext {
    BridgeContext {
        repo: db.clone(),
        conn: db.clone(),
        repository_id: REPO_ID.to_string(),
        worktree_id: None,
        source: BridgeSource::DeepseekHarness,
    }
}

fn mcp_ctx(db: &sea_orm::DatabaseConnection) -> BridgeContext {
    BridgeContext {
        repo: db.clone(),
        conn: db.clone(),
        repository_id: REPO_ID.to_string(),
        worktree_id: None,
        source: BridgeSource::Mcp,
    }
}

fn req(method: &str, params: Value) -> BridgeRequest {
    BridgeRequest {
        jsonrpc: JSONRPC_VERSION.to_string(),
        method: method.to_string(),
        params: Some(params),
        id: Some(json!(1)),
    }
}

async fn open_session(ctx: &BridgeContext, session_id: &str, now_ms: i64) {
    storage::open_session_for_source(
        &ctx.conn,
        ctx.source,
        session_id,
        &ctx.repository_id,
        None,
        None,
        None,
        Some("agent-x"),
        now_ms,
    )
    .await
    .expect("open session");
}

async fn create_checkpoint(
    ctx: &BridgeContext,
    session_id: &str,
    operation_id: &str,
    checkpoint_id: &str,
) -> Value {
    let resp = dispatch_mutation(
        ctx,
        &req(
            "checkpoint.create",
            json!({
                "session_id": session_id,
                "operation_id": operation_id,
                "checkpoint_id": checkpoint_id,
                "target_oid": "1111111111111111111111111111111111111111"
            }),
        ),
    )
    .await
    .expect("checkpoint.create must succeed")
    .expect("checkpoint.create response");
    assert!(resp.error.is_none(), "unexpected error: {:?}", resp.error);
    resp.result.expect("result")
}

async fn read_params_digest(
    db: &sea_orm::DatabaseConnection,
    table: &str,
    operation_id: &str,
) -> String {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            format!("SELECT params_digest FROM {table} WHERE operation_id = ?"),
            [operation_id.into()],
        ))
        .await
        .expect("query params_digest")
        .expect("operation row must exist");
    row.try_get_by_index::<String>(0).expect("params_digest")
}

#[tokio::test]
async fn harness_context_excludes_mcp() {
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    open_session(&m, "mcp~actor-1", 200).await;

    let resp = dispatch_read(&h, &req("context.get", json!({})))
        .await
        .expect("context.get")
        .expect("response");
    let sessions = resp.result.expect("result")["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .clone();
    assert!(sessions.iter().any(|s| s["session_id"] == "h-session-1"));
    assert!(
        !sessions.iter().any(|s| s["session_id"] == "mcp~actor-1"),
        "Harness context.get leaked MCP session: {sessions:?}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn harness_checkpoint_list_excludes_mcp() {
    let _repo = isolated_repo_cwd().await;
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    open_session(&m, "mcp~actor-1", 200).await;
    create_checkpoint(&h, "h-session-1", "h-op-1", "h-ck-1").await;
    create_checkpoint(&m, "mcp~actor-1", "m-op-1", "m-ck-1").await;

    let resp = dispatch_read(&h, &req("checkpoint.list", json!({})))
        .await
        .expect("checkpoint.list")
        .expect("response");
    let checkpoints = resp.result.expect("result")["data"]["checkpoints"]
        .as_array()
        .expect("checkpoints array")
        .clone();
    assert!(checkpoints.iter().any(|c| c["checkpoint_id"] == "h-ck-1"));
    assert!(
        !checkpoints.iter().any(|c| c["checkpoint_id"] == "m-ck-1"),
        "Harness checkpoint.list leaked MCP checkpoint: {checkpoints:?}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn harness_status_unaffected_by_mcp_rows() {
    let _repo = isolated_repo_cwd().await;
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    create_checkpoint(&h, "h-session-1", "h-op-1", "h-ck-1").await;
    dispatch_ingress(
        &h,
        &req(
            "event.append",
            json!({
                "session_id": "h-session-1",
                "events": [{"seq": 1, "type": "turn", "payload": "{\"ok\":true}"}]
            }),
        ),
    )
    .await
    .expect("harness event.append");

    let before = dispatch_read(&h, &req("status.get", json!({})))
        .await
        .expect("status.get before")
        .expect("response")
        .result
        .expect("result")["data"]
        .clone();

    open_session(&m, "mcp~actor-1", 200).await;
    create_checkpoint(&m, "mcp~actor-1", "m-op-1", "m-ck-1").await;

    let after = dispatch_read(&h, &req("status.get", json!({})))
        .await
        .expect("status.get after")
        .expect("response")
        .result
        .expect("result")["data"]
        .clone();

    assert_eq!(after, before);
}

#[tokio::test]
async fn harness_history_unaffected_by_mcp_rows() {
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;

    let before = dispatch_read(&h, &req("history.search", json!({})))
        .await
        .expect("history.search before")
        .expect("response")
        .result
        .expect("result")["data"]["sessions"]
        .clone();

    open_session(&m, "mcp~actor-1", 200).await;

    let after = dispatch_read(&h, &req("history.search", json!({})))
        .await
        .expect("history.search after")
        .expect("response")
        .result
        .expect("result")["data"]["sessions"]
        .clone();

    assert_eq!(after, before);
}

#[tokio::test]
#[serial(cwd)]
async fn harness_checkpoint_show_cannot_see_mcp() {
    let _repo = isolated_repo_cwd().await;
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&m, "mcp~actor-1", 200).await;
    create_checkpoint(&m, "mcp~actor-1", "m-op-1", "m-ck-only").await;

    let err = dispatch_read(
        &h,
        &req("checkpoint.show", json!({"checkpoint_id": "m-ck-only"})),
    )
    .await
    .expect_err("Harness checkpoint.show must not see MCP checkpoint");
    assert_eq!(err.stable_code, "LBR-AGENT-032");
}

#[tokio::test]
#[serial(cwd)]
async fn harness_checkpoint_diff_cannot_see_mcp() {
    let _repo = isolated_repo_cwd().await;
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&m, "mcp~actor-1", 200).await;
    create_checkpoint(&m, "mcp~actor-1", "m-op-1", "m-ck-diff").await;

    let err = dispatch_read(
        &h,
        &req(
            "diff.get",
            json!({"mode": "checkpoint", "checkpoint_id": "m-ck-diff"}),
        ),
    )
    .await
    .expect_err("Harness diff.get mode=checkpoint must not see MCP checkpoint");
    assert_eq!(err.stable_code, "LBR-AGENT-032");
}

#[tokio::test]
#[serial(cwd)]
async fn same_operation_id_harness_first() {
    let _repo = isolated_repo_cwd().await;
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    open_session(&m, "mcp~actor-1", 200).await;

    let h_res = create_checkpoint(&h, "h-session-1", "op-1", "ck-shared").await;
    assert_eq!(h_res["created"], true);

    let m_res = create_checkpoint(&m, "mcp~actor-1", "op-1", "ck-shared").await;
    assert_eq!(m_res["created"], true);
    assert_eq!(m_res["provenance"]["actor"]["kind"], "mcp");
}

#[tokio::test]
#[serial(cwd)]
async fn same_operation_id_mcp_first() {
    let _repo = isolated_repo_cwd().await;
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    open_session(&m, "mcp~actor-1", 200).await;

    let m_res = create_checkpoint(&m, "mcp~actor-1", "op-1", "ck-shared").await;
    assert_eq!(m_res["created"], true);

    let h_res = create_checkpoint(&h, "h-session-1", "op-1", "ck-shared").await;
    assert_eq!(h_res["created"], true);
    assert_eq!(h_res["provenance"]["actor"]["kind"], "deepseek-harness");
}

#[tokio::test]
#[serial(cwd)]
async fn harness_digest_unaffected_harness_first() {
    let _repo = isolated_repo_cwd().await;
    let solo_db = fresh_db().await;
    let solo_h = harness_ctx(&solo_db);
    open_session(&solo_h, "h-session-1", 100).await;
    create_checkpoint(&solo_h, "h-session-1", "op-1", "ck-1").await;
    let expected = read_params_digest(&solo_db, "agent_bridge_operation", "op-1").await;

    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    open_session(&m, "mcp~actor-1", 200).await;
    create_checkpoint(&h, "h-session-1", "op-1", "ck-1").await;
    create_checkpoint(&m, "mcp~actor-1", "op-1", "ck-different").await;

    let actual = read_params_digest(&db, "agent_bridge_operation", "op-1").await;
    assert_eq!(actual, expected);
}

#[tokio::test]
#[serial(cwd)]
async fn harness_digest_unaffected_mcp_first() {
    let _repo = isolated_repo_cwd().await;
    let solo_db = fresh_db().await;
    let solo_h = harness_ctx(&solo_db);
    open_session(&solo_h, "h-session-1", 100).await;
    create_checkpoint(&solo_h, "h-session-1", "op-1", "ck-1").await;
    let expected = read_params_digest(&solo_db, "agent_bridge_operation", "op-1").await;

    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    open_session(&m, "mcp~actor-1", 200).await;
    create_checkpoint(&m, "mcp~actor-1", "op-1", "ck-different").await;
    create_checkpoint(&h, "h-session-1", "op-1", "ck-1").await;

    let actual = read_params_digest(&db, "agent_bridge_operation", "op-1").await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn mcp_cannot_use_harness_session() {
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-only-session", 100).await;

    let err = dispatch_mutation(
        &m,
        &req(
            "checkpoint.create",
            json!({
                "session_id": "h-only-session",
                "operation_id": "op-cross-1",
                "checkpoint_id": "ck-cross-1"
            }),
        ),
    )
    .await
    .expect_err("MCP must reject Harness session id");
    assert_eq!(err.stable_code, "LBR-AGENT-032");
}

#[tokio::test]
async fn harness_cannot_use_mcp_session() {
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&m, "mcp~only-session", 100).await;

    let err = dispatch_mutation(
        &h,
        &req(
            "checkpoint.create",
            json!({
                "session_id": "mcp~only-session",
                "operation_id": "op-cross-2",
                "checkpoint_id": "ck-cross-2"
            }),
        ),
    )
    .await
    .expect_err("Harness must reject MCP session id");
    assert_eq!(err.stable_code, "LBR-AGENT-032");
}

#[tokio::test]
async fn workspace_owner_uses_context_source() {
    let db = fresh_db().await;
    let m = mcp_ctx(&db);
    open_session(&m, "mcp~workbuddy", 100).await;
    let tmp = tempfile::tempdir().expect("tempdir");

    let resp = dispatch_workspace(
        &m,
        &req(
            "workspace.claim",
            json!({
                "session_id": "mcp~workbuddy",
                "path": tmp.path().to_str().expect("utf8 path"),
                "lease_ttl_ms": 60_000
            }),
        ),
    )
    .await
    .expect("workspace.claim")
    .expect("response");
    assert!(resp.error.is_none(), "unexpected error: {:?}", resp.error);
    let result = resp.result.expect("result");
    assert_eq!(result["owner"], "mcp:mcp~workbuddy");
}

#[tokio::test]
async fn mcp_status_reports_zero_events() {
    let db = fresh_db().await;
    let h = harness_ctx(&db);
    let m = mcp_ctx(&db);
    open_session(&h, "h-session-1", 100).await;
    dispatch_ingress(
        &h,
        &req(
            "event.append",
            json!({
                "session_id": "h-session-1",
                "events": [{"seq": 1, "type": "turn", "payload": "{\"ok\":true}"}]
            }),
        ),
    )
    .await
    .expect("harness event.append");
    open_session(&m, "mcp~actor-1", 200).await;

    let resp = dispatch_read(&m, &req("status.get", json!({})))
        .await
        .expect("mcp status.get")
        .expect("response");
    let data = &resp.result.expect("result")["data"];
    assert_eq!(data["bridge_sessions"], 1);
    assert_eq!(data["bridge_events"], 0);
}

#[tokio::test]
async fn mcp_context_rejects_ingress() {
    let db = fresh_db().await;
    let m = mcp_ctx(&db);
    open_session(&m, "mcp~actor-1", 200).await;

    let err = dispatch_ingress(
        &m,
        &req(
            "event.append",
            json!({
                "session_id": "mcp~actor-1",
                "events": [{"seq": 1, "type": "turn", "payload": "{\"ok\":true}"}]
            }),
        ),
    )
    .await
    .expect_err("MCP context must reject event.append ingress");
    assert_eq!(err.stable_code, "LBR-AGENT-032");
}
