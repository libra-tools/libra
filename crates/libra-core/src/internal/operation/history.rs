//! Operation v2 history snapshot queries shared between `libra op` and `libra-gui`.

use sea_orm::{ConnectionTrait, DbBackend, Statement};

use crate::utils::error::{CliError, CliResult};

/// Canonical newest-first Operation v2 history ranking CTE.
#[doc(hidden)]
pub const OPERATION_HISTORY_CTE: &str = r#"
WITH ranked AS (
    SELECT op_id,
           COALESCE(command_name, kind) AS command_name,
           COALESCE(description, kind) AS description,
           COALESCE(actor, '') AS actor,
           start_ts, end_ts, status,
           post_view_oid AS view_id,
           ROW_NUMBER() OVER (
               ORDER BY end_ts DESC, start_ts DESC, op_id DESC
           ) - 1 AS history_index
      FROM operation
     WHERE repo_id = ?
)
"#;

/// Column projection matching [`operation_history_entry_from_row`].
#[doc(hidden)]
pub const OPERATION_HISTORY_FIELDS: &str =
    "op_id, command_name, description, actor, start_ts, end_ts, status, view_id, history_index";

/// The shared snapshot cap for the window's Operation projection.
#[doc(hidden)]
pub const OPERATION_SNAPSHOT_CAP: usize = 50_000;

/// One ranked Operation v2 history entry.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct OperationHistoryEntry {
    pub index: usize,
    pub op_id: String,
    pub command_name: String,
    pub description: String,
    pub actor: String,
    pub status: String,
    pub start_ts: i64,
    pub end_ts: Option<i64>,
    pub view_id: String,
}

/// Read the whole Operation v2 history as one id snapshot for the window.
/// Returns rows (bounded by [`OPERATION_SNAPSHOT_CAP`]) and whether the
/// snapshot was truncated at the cap.
#[doc(hidden)]
pub async fn operation_snapshot_rows<C: ConnectionTrait>(
    db: &C,
    repo_id: &str,
) -> CliResult<(Vec<OperationHistoryEntry>, bool)> {
    let sql = format!(
        "{OPERATION_HISTORY_CTE} SELECT {OPERATION_HISTORY_FIELDS} FROM ranked \
         ORDER BY history_index LIMIT ?"
    );
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            sql,
            [
                repo_id.to_string().into(),
                (OPERATION_SNAPSHOT_CAP as i64 + 1).into(),
            ],
        ))
        .await
        .map_err(|error| CliError::fatal(format!("failed to snapshot operations: {error}")))?;
    let truncated = rows.len() > OPERATION_SNAPSHOT_CAP;
    let mut entries = Vec::with_capacity(rows.len().min(OPERATION_SNAPSHOT_CAP));
    for row in rows.iter().take(OPERATION_SNAPSHOT_CAP) {
        entries.push(operation_history_entry_from_row(row)?);
    }
    Ok((entries, truncated))
}

/// Decode one row returned by [`OPERATION_HISTORY_CTE`] + [`OPERATION_HISTORY_FIELDS`].
#[doc(hidden)]
pub fn operation_history_entry_from_row(
    row: &sea_orm::QueryResult,
) -> CliResult<OperationHistoryEntry> {
    macro_rules! field {
        ($name:literal, $ty:ty) => {
            row.try_get::<$ty>("", $name).map_err(|error| {
                CliError::fatal(format!(
                    "failed to read operation history field '{}': {error}",
                    $name
                ))
            })?
        };
    }

    let raw_start_ts = field!("start_ts", i64);
    let raw_end_ts = field!("end_ts", Option<i64>);
    let (start_ts, end_ts) = (
        raw_start_ts.div_euclid(1000),
        raw_end_ts.map(|timestamp| timestamp.div_euclid(1000)),
    );
    let stored_status = field!("status", String);
    let status = match stored_status.as_str() {
        "success" => "succeeded".to_string(),
        "aborted" => "canceled".to_string(),
        status => status.to_string(),
    };
    let history_index = field!("history_index", i64);
    let index = usize::try_from(history_index)
        .map_err(|_| CliError::fatal("operation history index is out of range"))?;

    Ok(OperationHistoryEntry {
        index,
        op_id: field!("op_id", String),
        command_name: field!("command_name", String),
        description: field!("description", String),
        actor: field!("actor", String),
        status,
        start_ts,
        end_ts,
        view_id: field!("view_id", String),
    })
}
