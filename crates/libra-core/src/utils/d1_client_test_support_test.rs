use super::D1Client;

/// One-shot injected D1 failure: the first statement whose SQL contains
/// `needle` fails with `message` instead of executing.
type InjectedFailure = std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>;

/// Deterministic Cloudflare D1 `/query` mock backed by an in-memory SQLite
/// database. Used by B3-09 migration tests and the cloud agent-capture
/// pipeline tests so D1 paths never touch live Cloudflare credentials.
pub struct MockD1 {
    base_url: String,
    fail_once: InjectedFailure,
    request_bodies: std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockD1 {
    pub async fn spawn() -> Self {
        use std::sync::Arc;

        use axum::{Json, Router, routing::post};
        use sea_orm::{ConnectionTrait, Database, Statement};
        use tokio::sync::Mutex;

        // One connection owns the in-memory DB for the lifetime of the mock.
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("open mock D1 sqlite");
        db.execute_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT 1".to_string(),
        ))
        .await
        .expect("ping mock D1 sqlite");
        let db = Arc::new(Mutex::new(db));
        let fail_once: InjectedFailure = Arc::new(std::sync::Mutex::new(None));
        let request_bodies = Arc::new(Mutex::new(Vec::new()));
        let fail_flag = fail_once.clone();
        let db_for_handler = db.clone();
        let request_bodies_for_handler = request_bodies.clone();

        let app = Router::new().route(
            "/client/v4/accounts/{account}/d1/database/{database}/query",
            post(move |Json(body): Json<serde_json::Value>| {
                let db = db_for_handler.clone();
                let fail_flag = fail_flag.clone();
                let request_bodies = request_bodies_for_handler.clone();
                async move {
                    request_bodies.lock().await.push(body.clone());
                    let sql = body
                        .get("sql")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let params = body
                        .get("params")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();

                    let injected = fail_flag
                        .lock()
                        .ok()
                        .and_then(|mut slot| match slot.as_ref() {
                            Some((needle, _)) if sql.contains(needle.as_str()) => slot.take(),
                            _ => None,
                        });
                    if let Some((_, message)) = injected {
                        return Json(serde_json::json!({
                            "success": false,
                            "errors": [{ "code": 7500, "message": message }],
                            "messages": [],
                            "result": null
                        }));
                    }

                    let rendered = substitute_d1_params(&sql, &params);
                    let conn = db.lock().await;
                    match run_mock_d1_sql(&conn, &rendered).await {
                        Ok((rows, changes)) => Json(serde_json::json!({
                            "success": true,
                            "errors": [],
                            "messages": [],
                            "result": [{
                                "results": rows,
                                "success": true,
                                "meta": {
                                    "changes": changes,
                                    "duration": 0.0,
                                    "last_row_id": 0,
                                    "rows_read": rows.len() as i64,
                                    "rows_written": changes
                                }
                            }]
                        })),
                        Err(message) => Json(serde_json::json!({
                            "success": false,
                            "errors": [{ "code": 7501, "message": message }],
                            "messages": [],
                            "result": null
                        })),
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock D1");
        let addr = listener.local_addr().expect("mock D1 addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve mock D1");
        });

        Self {
            base_url: format!("http://{addr}/client/v4"),
            fail_once,
            request_bodies,
            _task: task,
        }
    }

    pub fn client(&self) -> D1Client {
        D1Client::new_with_api_base_url(
            "account".into(),
            "token".into(),
            "database".into(),
            &self.base_url,
        )
        .expect("mock D1 client")
    }

    /// Fail the next statement whose SQL contains `needle` with `message`
    /// (D1 error code 7500); later matching statements execute normally.
    pub fn fail_once_when_sql_contains(&self, needle: &str, message: &str) {
        if let Ok(mut slot) = self.fail_once.lock() {
            *slot = Some((needle.to_string(), message.to_string()));
        }
    }

    pub fn fail_next_object_format_alter(&self) {
        self.fail_once_when_sql_contains(
            "ADD COLUMN object_format",
            "injected ALTER failure for object_format",
        );
    }

    pub async fn request_bodies(&self) -> Vec<serde_json::Value> {
        self.request_bodies.lock().await.clone()
    }
}

fn substitute_d1_params(sql: &str, params: &[serde_json::Value]) -> String {
    let mut out = sql.to_string();
    for (index, value) in params.iter().enumerate().rev() {
        let placeholder = format!("?{}", index + 1);
        let literal = match value {
            serde_json::Value::Null => "NULL".to_string(),
            serde_json::Value::Bool(flag) => {
                if *flag {
                    "1".to_string()
                } else {
                    "0".to_string()
                }
            }
            serde_json::Value::Number(number) => number.to_string(),
            serde_json::Value::String(text) => {
                format!("'{}'", text.replace('\'', "''"))
            }
            other => format!("'{}'", other.to_string().replace('\'', "''")),
        };
        out = out.replace(&placeholder, &literal);
    }
    out
}

async fn run_mock_d1_sql(
    conn: &sea_orm::DatabaseConnection,
    sql: &str,
) -> Result<(Vec<serde_json::Value>, i64), String> {
    use sea_orm::{ConnectionTrait, Statement};

    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    let returns_rows =
        upper.starts_with("SELECT") || upper.starts_with("PRAGMA") || upper.contains(" RETURNING ");

    if returns_rows {
        let rows = conn
            .query_all_raw(Statement::from_string(
                conn.get_database_backend(),
                sql.to_string(),
            ))
            .await
            .map_err(|error| error.to_string())?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(mock_d1_row_to_json(&row)?);
        }
        Ok((out, 0))
    } else {
        let result = conn
            .execute_raw(Statement::from_string(
                conn.get_database_backend(),
                sql.to_string(),
            ))
            .await
            .map_err(|error| error.to_string())?;
        Ok((Vec::new(), result.rows_affected() as i64))
    }
}

fn mock_d1_row_to_json(row: &sea_orm::QueryResult) -> Result<serde_json::Value, String> {
    use sea_orm::sqlx::{Column, Row, TypeInfo, ValueRef};

    let sqlx_row = row
        .try_as_sqlite_row()
        .ok_or_else(|| "mock D1 row is not a SqliteRow".to_string())?;
    let mut map = serde_json::Map::new();
    for column in sqlx_row.columns() {
        let name = column.name();
        let raw = sqlx_row
            .try_get_raw(name)
            .map_err(|error| error.to_string())?;
        let value = if raw.is_null() {
            serde_json::Value::Null
        } else {
            match column.type_info().name() {
                "TEXT" | "DATETIME" | "VARCHAR" => {
                    let text: String = sqlx_row.try_get(name).map_err(|error| error.to_string())?;
                    serde_json::Value::String(text)
                }
                "INTEGER" | "BIGINT" | "INT" => {
                    let number: i64 = sqlx_row.try_get(name).map_err(|error| error.to_string())?;
                    serde_json::json!(number)
                }
                "REAL" | "FLOAT" | "DOUBLE" => {
                    let number: f64 = sqlx_row.try_get(name).map_err(|error| error.to_string())?;
                    serde_json::json!(number)
                }
                _ => {
                    if let Ok(text) = sqlx_row.try_get::<String, _>(name) {
                        serde_json::Value::String(text)
                    } else if let Ok(number) = sqlx_row.try_get::<i64, _>(name) {
                        serde_json::json!(number)
                    } else if let Ok(number) = sqlx_row.try_get::<f64, _>(name) {
                        serde_json::json!(number)
                    } else {
                        serde_json::Value::Null
                    }
                }
            }
        };
        map.insert(name.to_string(), value);
    }
    Ok(serde_json::Value::Object(map))
}
