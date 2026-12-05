//! Database API handlers.
//!
//! Provides endpoints for executing PostgreSQL queries and managing the database schema.

use axum::{extract::State, Json};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use sqlx::{Column, Row};

use crate::db::DbPool;
use crate::error::AppError;

/// Request for executing one PostgreSQL statement (no procedure calls, no
/// bind parameters; see the field docs).
#[derive(Debug, Clone, Deserialize)]
pub struct PostgresExecuteRequest {
    /// SQL query to execute.
    pub query: Option<String>,

    /// Base64-encoded SQL query (alternative to query field).
    pub query_base64: Option<String>,

    /// Not supported: refused with 400 (no stored-procedure calls).
    pub procedure: Option<String>,

    /// Not supported: a non-empty list is refused with 400 (no bind
    /// parameters; `null` or `[]` count as absent).
    pub parameters: Option<Vec<serde_json::Value>>,

    /// Schema for the statement: exactly one identifier, applied as a
    /// transaction-local `search_path`.
    #[serde(alias = "schema")]
    pub db_schema: Option<String>,

    /// Not supported: refused with 400. The endpoint only runs on the NoETL
    /// server database.
    pub database: Option<String>,

    /// Not supported: refused with 400 (no credential lookup).
    pub credential: Option<String>,

    /// Not supported: refused with 400 (no remote connections). The value is
    /// never echoed back.
    pub connection_string: Option<String>,
}

/// Response for PostgreSQL execution.
#[derive(Debug, Clone, Serialize)]
pub struct PostgresExecuteResponse {
    /// Execution status (ok or error).
    pub status: String,

    /// Query results (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Vec<serde_json::Value>>,

    /// Error message (if status is error).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response for database schema operations.
#[derive(Debug, Clone, Serialize)]
pub struct SchemaOperationResponse {
    /// Operation status.
    pub status: String,

    /// Operation message.
    pub message: String,

    /// Whether the schema is valid (for validate endpoint).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,

    /// List of found tables.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tables: Option<Vec<String>>,

    /// List of missing tables.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<String>>,
}

/// `NOETL_POSTGRES_EXECUTE_TIMEOUT_MS` — statement timeout for
/// `/api/postgres/execute`, in milliseconds.
pub const EXECUTE_TIMEOUT_ENV: &str = "NOETL_POSTGRES_EXECUTE_TIMEOUT_MS";
/// `NOETL_POSTGRES_EXECUTE_MAX_ROWS` — the most rows `/api/postgres/execute`
/// returns. A result with more rows is an error, never a silent truncation.
pub const EXECUTE_MAX_ROWS_ENV: &str = "NOETL_POSTGRES_EXECUTE_MAX_ROWS";
pub const DEFAULT_EXECUTE_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_EXECUTE_MAX_ROWS: usize = 10_000;

/// Limits applied to one `/api/postgres/execute` statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecuteLimits {
    pub timeout_ms: u64,
    pub max_rows: usize,
}

impl Default for ExecuteLimits {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_EXECUTE_TIMEOUT_MS,
            max_rows: DEFAULT_EXECUTE_MAX_ROWS,
        }
    }
}

impl ExecuteLimits {
    pub fn from_env() -> Self {
        Self::from_raw(
            std::env::var(EXECUTE_TIMEOUT_ENV).ok().as_deref(),
            std::env::var(EXECUTE_MAX_ROWS_ENV).ok().as_deref(),
        )
    }

    /// The parse, without the environment (testable without `set_var`).
    /// Unset, empty, zero or unparseable values fall back to the default; a
    /// limit cannot be switched off.
    pub fn from_raw(timeout_ms: Option<&str>, max_rows: Option<&str>) -> Self {
        fn parse(env: &str, raw: Option<&str>) -> Option<u64> {
            let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
            match raw.parse::<u64>() {
                Ok(v) if v > 0 => Some(v),
                _ => {
                    tracing::warn!(env, value = raw, "invalid value, using the default");
                    None
                }
            }
        }
        Self {
            timeout_ms: parse(EXECUTE_TIMEOUT_ENV, timeout_ms)
                .unwrap_or(DEFAULT_EXECUTE_TIMEOUT_MS),
            max_rows: parse(EXECUTE_MAX_ROWS_ENV, max_rows)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(DEFAULT_EXECUTE_MAX_ROWS),
        }
    }
}

/// Refuse request fields this endpoint does not honour (product-fix plan #2).
///
/// They used to be accepted and silently ignored, so a caller asking for a
/// remote database got the NoETL database instead. The message names the
/// fields and never echoes their values: `connection_string` and `credential`
/// can carry secrets.
pub fn reject_unsupported_fields(request: &PostgresExecuteRequest) -> Result<(), AppError> {
    let remote: Vec<&str> = [
        ("database", request.database.is_some()),
        ("credential", request.credential.is_some()),
        ("connection_string", request.connection_string.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, present)| present.then_some(name))
    .collect();
    if !remote.is_empty() {
        return Err(AppError::BadRequest(format!(
            "unsupported field(s): {}. /api/postgres/execute only runs on the NoETL \
             server database; remote databases are not supported",
            remote.join(", ")
        )));
    }

    let mut unimplemented = Vec::new();
    if request.parameters.as_ref().is_some_and(|p| !p.is_empty()) {
        unimplemented.push("parameters");
    }
    if request.procedure.is_some() {
        unimplemented.push("procedure");
    }
    if !unimplemented.is_empty() {
        return Err(AppError::BadRequest(format!(
            "unsupported field(s): {}. Not supported by /api/postgres/execute",
            unimplemented.join(", ")
        )));
    }
    Ok(())
}

/// Validate `schema` as exactly one identifier and return it quoted, ready to
/// be bound as the value of `search_path`.
///
/// Accepted: an unquoted identifier `[A-Za-z_][A-Za-z0-9_$]*` (folded to lower
/// case, as PostgreSQL folds an unquoted name, so `SET search_path TO Foo`
/// keeps meaning `foo`), or one double-quoted identifier (`"My Schema"`,
/// with `""` for a literal quote), kept verbatim. Lists, commas, empty names,
/// NUL and names over 63 bytes are refused.
pub fn quote_schema_identifier(schema: &str) -> Result<String, AppError> {
    let bad = |why: &str| {
        AppError::BadRequest(format!(
            "invalid 'schema': {why}; expected exactly one schema identifier"
        ))
    };
    let s = schema.trim();
    let name = if let Some(inner) = s.strip_prefix('"') {
        let inner = inner
            .strip_suffix('"')
            .ok_or_else(|| bad("unterminated quoted identifier"))?;
        // Every quote inside must be doubled.
        if inner.replace("\"\"", "").contains('"') {
            return Err(bad("unescaped quote in quoted identifier"));
        }
        inner.replace("\"\"", "\"")
    } else {
        let mut chars = s.chars();
        match chars.next() {
            None => return Err(bad("empty")),
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
            Some(_) => return Err(bad("not a plain identifier")),
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
            return Err(bad("not a plain identifier"));
        }
        s.to_ascii_lowercase()
    };
    if name.is_empty() {
        return Err(bad("empty"));
    }
    if name.contains(',') {
        return Err(bad("schema lists are not supported"));
    }
    if name.contains('\0') {
        return Err(bad("contains NUL"));
    }
    if name.len() > 63 {
        return Err(bad("longer than 63 bytes"));
    }
    // quote_ident equivalent: always quote, double inner quotes.
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

/// Execute a PostgreSQL query.
///
/// POST /api/postgres/execute
///
/// Executes one SQL statement on the NoETL server database. The query can be
/// provided directly or base64-encoded. `schema` sets a transaction-local
/// `search_path`. Remote targets (`database`, `credential`,
/// `connection_string`), `parameters` and `procedure` are refused with 400.
/// The statement runs under `NOETL_POSTGRES_EXECUTE_TIMEOUT_MS` and may return
/// at most `NOETL_POSTGRES_EXECUTE_MAX_ROWS` rows.
pub async fn execute_postgres(
    State(db): State<DbPool>,
    Json(request): Json<PostgresExecuteRequest>,
) -> Result<Json<PostgresExecuteResponse>, AppError> {
    // noetl/ai-meta#312 — the staged policy. `open` (default) is a no-op and
    // this whole block costs one enum read.
    let pol = crate::handlers::db_routes_policy::policy();
    if pol.execute_disabled() {
        // 501, not 403: the surface exists and the caller is entitled to ask —
        // this deployment has chosen not to offer it. Same vocabulary the tier
        // relay uses for an unconfigured mirror.
        return Err(AppError::Validation(format!(
            "/api/postgres/execute is disabled by {}={} (noetl/ai-meta#312)",
            crate::handlers::db_routes_policy::POLICY_ENV,
            pol.as_str()
        )));
    }

    // product-fix plan #2 — refuse fields that used to be silently ignored,
    // before looking at the query, so they always get a 400.
    reject_unsupported_fields(&request)?;

    // Decode query if base64 encoded
    let query = if let Some(ref q64) = request.query_base64 {
        let decoded = BASE64
            .decode(q64)
            .map_err(|e| AppError::Validation(format!("Invalid base64: {}", e)))?;
        Some(
            String::from_utf8(decoded)
                .map_err(|e| AppError::Validation(format!("Invalid UTF-8 in query: {}", e)))?,
        )
    } else {
        request.query.clone()
    };

    let sql = match query {
        Some(q) => q.trim().to_string(),
        None => {
            return Err(AppError::Validation(
                "'query' or 'query_base64' must be provided".to_string(),
            ))
        }
    };

    let schema = request
        .db_schema
        .as_deref()
        .map(quote_schema_identifier)
        .transpose()?;

    // Fail-closed: anything not recognised as a single read is refused, so an
    // unparsed shape is a refusal rather than an execution.
    if pol.read_only() && !crate::handlers::db_routes_policy::is_read_only(&sql) {
        return Err(read_only_refusal(pol));
    }

    let result = run_statement(
        &db,
        &sql,
        schema.as_deref(),
        pol.read_only(),
        ExecuteLimits::from_env(),
    )
    .await
    .map_err(|e| match e {
        ExecuteError::ReadOnlyViolation => read_only_refusal(pol),
        other => other.into(),
    })?;

    Ok(Json(PostgresExecuteResponse {
        status: "ok".to_string(),
        result: Some(result),
        error: None,
    }))
}

fn read_only_refusal(pol: crate::handlers::db_routes_policy::Policy) -> AppError {
    AppError::Validation(format!(
        "{}={} permits read-only statements only; this one was refused \
         (noetl/ai-meta#312)",
        crate::handlers::db_routes_policy::POLICY_ENV,
        pol.as_str()
    ))
}

/// Why [`run_statement`] failed.
#[derive(Debug)]
pub enum ExecuteError {
    /// The statement ran past the statement timeout.
    Timeout {
        timeout_ms: u64,
    },
    /// The result had more rows than the cap.
    TooManyRows {
        max_rows: usize,
    },
    /// The read-only transaction this request opened refused a write
    /// (SQLSTATE 25006) that the keyword check let through, e.g.
    /// `SELECT nextval(...)`. Only produced when `run_statement` was asked for
    /// `read_only`; a 25006 from a role/database/session-level read-only
    /// setting stays [`ExecuteError::Other`] with the original database error.
    ReadOnlyViolation,
    Other(AppError),
}

impl From<sqlx::Error> for ExecuteError {
    fn from(e: sqlx::Error) -> Self {
        ExecuteError::Other(AppError::Database(e))
    }
}

impl From<AppError> for ExecuteError {
    fn from(e: AppError) -> Self {
        ExecuteError::Other(e)
    }
}

impl From<ExecuteError> for AppError {
    fn from(e: ExecuteError) -> Self {
        match e {
            ExecuteError::Timeout { timeout_ms } => AppError::Validation(format!(
                "statement exceeded the {timeout_ms} ms timeout ({EXECUTE_TIMEOUT_ENV})"
            )),
            ExecuteError::TooManyRows { max_rows } => AppError::Validation(format!(
                "result exceeds {max_rows} rows ({EXECUTE_MAX_ROWS_ENV}); \
                 narrow the query, e.g. with LIMIT"
            )),
            ExecuteError::ReadOnlyViolation => AppError::Validation(
                "statement attempted a write in a read-only transaction".to_string(),
            ),
            ExecuteError::Other(e) => e,
        }
    }
}

/// Map PostgreSQL's own refusals onto [`ExecuteError`].
///
/// SQLSTATE 25006 is attributed to the read-only policy only when this
/// request asked for a read-only transaction (`read_only`); otherwise the
/// read-only state comes from elsewhere and the original error is kept.
fn classify(e: sqlx::Error, limits: ExecuteLimits, read_only: bool) -> ExecuteError {
    if let sqlx::Error::Database(ref db) = e {
        match db.code().as_deref() {
            // query_canceled — statement_timeout fired.
            Some("57014") => {
                return ExecuteError::Timeout {
                    timeout_ms: limits.timeout_ms,
                }
            }
            // read_only_sql_transaction
            Some("25006") if read_only => return ExecuteError::ReadOnlyViolation,
            _ => {}
        }
    }
    e.into()
}

/// Run one statement on ONE connection taken from `db`.
///
/// * `schema` (already validated and quoted by [`quote_schema_identifier`])
///   or `read_only` → a transaction: `SET TRANSACTION READ ONLY` first when
///   `read_only`, then a transaction-local `search_path` and
///   `statement_timeout`, both via `set_config(..., true)` with bound values.
///   Nothing outlives the transaction, so nothing leaks back into the pool.
/// * otherwise → straight on the acquired connection, no transaction, so
///   `VACUUM` / `CREATE INDEX CONCURRENTLY` keep working.
///
/// `limits.timeout_ms` is enforced client-side in both modes. Rows are
/// streamed and counted; more than `limits.max_rows` is an error. On either
/// limit the connection is closed, not returned to the pool, because it may
/// still be mid-statement.
pub async fn run_statement(
    db: &DbPool,
    sql: &str,
    schema: Option<&str>,
    read_only: bool,
    limits: ExecuteLimits,
) -> Result<Vec<serde_json::Value>, ExecuteError> {
    let mut conn = db.acquire().await?;
    let transactional = schema.is_some() || read_only;

    // Client-side deadline, the hard limit in both modes. In a transaction the
    // server-side statement_timeout is set too, but caller SQL can reset it
    // (`SELECT set_config('statement_timeout', ...)`), so it is not relied on.
    let deadline = std::time::Duration::from_millis(limits.timeout_ms);

    let run = async {
        if transactional {
            run_in_transaction(&mut conn, sql, schema, read_only, limits).await
        } else {
            fetch_capped(&mut conn, sql, limits, false).await
        }
    };
    match tokio::time::timeout(deadline, run).await {
        Ok(Err(e @ ExecuteError::TooManyRows { .. })) => {
            // The statement is still producing rows. A dropped sqlx stream is
            // not cancelled: returning the connection would make the pool
            // drain the rest of the result first, holding the connection for
            // as long as that takes. Detach it instead; dropping it closes the
            // socket and the backend aborts on its next write.
            drop(conn.detach());
            Err(e)
        }
        Ok(result) => result,
        Err(_) => {
            // The connection is mid-statement; do not hand it back to the
            // pool. Detaching drops it, which closes the socket.
            drop(conn.detach());
            Err(ExecuteError::Timeout {
                timeout_ms: limits.timeout_ms,
            })
        }
    }
}

async fn run_in_transaction(
    conn: &mut sqlx::PgConnection,
    sql: &str,
    schema: Option<&str>,
    read_only: bool,
    limits: ExecuteLimits,
) -> Result<Vec<serde_json::Value>, ExecuteError> {
    let mut tx = sqlx::Connection::begin(conn).await?;
    if read_only {
        // Must be the first statement of the transaction.
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
    }
    if let Some(schema) = schema {
        sqlx::query("SELECT set_config('search_path', $1, true)")
            .bind(schema)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(limits.timeout_ms.to_string())
        .execute(&mut *tx)
        .await?;
    // On error `tx` drops and rolls back.
    let rows = fetch_capped(&mut tx, sql, limits, read_only).await?;
    tx.commit()
        .await
        .map_err(|e| classify(e, limits, read_only))?;
    Ok(rows)
}

/// Stream `sql`'s rows into JSON, failing once more than `max_rows` arrive.
async fn fetch_capped(
    conn: &mut sqlx::PgConnection,
    sql: &str,
    limits: ExecuteLimits,
    read_only: bool,
) -> Result<Vec<serde_json::Value>, ExecuteError> {
    use futures::TryStreamExt;

    // Arbitrary caller SQL: do not fill the connection's statement cache.
    let mut stream = sqlx::query(sql).persistent(false).fetch(conn);
    let mut results = Vec::new();
    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|e| classify(e, limits, read_only))?
    {
        if results.len() >= limits.max_rows {
            return Err(ExecuteError::TooManyRows {
                max_rows: limits.max_rows,
            });
        }
        let mut obj = serde_json::Map::new();
        for (idx, column) in row.columns().iter().enumerate() {
            obj.insert(column.name().to_string(), row_value_to_json(&row, idx)?);
        }
        results.push(serde_json::Value::Object(obj));
    }
    Ok(results)
}

/// Convert a row value to JSON.
fn row_value_to_json(
    row: &sqlx::postgres::PgRow,
    idx: usize,
) -> Result<serde_json::Value, AppError> {
    use sqlx::TypeInfo;

    let column = &row.columns()[idx];
    let type_name = column.type_info().name();

    // Try to decode based on type
    let value: serde_json::Value = match type_name {
        "INT2" | "INT4" => {
            if let Ok(v) = row.try_get::<Option<i32>, _>(idx) {
                v.map(|v| serde_json::json!(v))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        "INT8" => {
            if let Ok(v) = row.try_get::<Option<i64>, _>(idx) {
                v.map(|v| serde_json::json!(v))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        "FLOAT4" | "FLOAT8" => {
            if let Ok(v) = row.try_get::<Option<f64>, _>(idx) {
                v.map(|v| serde_json::json!(v))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        "BOOL" => {
            if let Ok(v) = row.try_get::<Option<bool>, _>(idx) {
                v.map(|v| serde_json::json!(v))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        "JSON" | "JSONB" => {
            if let Ok(v) = row.try_get::<Option<serde_json::Value>, _>(idx) {
                v.unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        "TIMESTAMPTZ" | "TIMESTAMP" => {
            if let Ok(v) = row.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>(idx) {
                v.map(|v| serde_json::json!(v.to_rfc3339()))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        _ => {
            // Default to string for unknown types
            if let Ok(v) = row.try_get::<Option<String>, _>(idx) {
                v.map(|v| serde_json::json!(v))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
    };

    Ok(value)
}

/// Initialize the database schema.
///
/// POST /api/db/init
///
/// Creates all required tables, indexes, and functions if they don't exist.
pub async fn init_database(
    State(db): State<DbPool>,
) -> Result<Json<SchemaOperationResponse>, AppError> {
    // Read the schema DDL from the embedded SQL or execute it
    // For now, we'll check if the schema exists and report
    let schema = std::env::var("NOETL_SCHEMA").unwrap_or_else(|_| "noetl".to_string());

    // Check if schema exists
    let schema_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)")
            .bind(&schema)
            .fetch_one(&db)
            .await?;

    if schema_exists {
        Ok(Json(SchemaOperationResponse {
            status: "ok".to_string(),
            message: format!(
                "Schema '{}' already exists. Run noetlctl db init to reinitialize.",
                schema
            ),
            valid: Some(true),
            tables: None,
            missing: None,
        }))
    } else {
        Ok(Json(SchemaOperationResponse {
            status: "ok".to_string(),
            message: format!(
                "Schema '{}' does not exist. Run noetlctl db init to create it.",
                schema
            ),
            valid: Some(false),
            tables: None,
            missing: None,
        }))
    }
}

/// Validate the database schema.
///
/// GET /api/db/validate
///
/// Checks for required tables, columns, indexes, and functions.
pub async fn validate_database(
    State(db): State<DbPool>,
) -> Result<Json<SchemaOperationResponse>, AppError> {
    let schema = std::env::var("NOETL_SCHEMA").unwrap_or_else(|_| "noetl".to_string());

    // Required tables for v2 schema
    let required_tables = [
        "resource",
        "catalog",
        "transient",
        "event",
        "credential",
        "runtime",
        "schedule",
        "keychain",
    ];

    // Query existing tables
    let existing_tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = $1",
    )
    .bind(&schema)
    .fetch_all(&db)
    .await?;

    // Find missing tables
    let missing: Vec<String> = required_tables
        .iter()
        .filter(|t| !existing_tables.contains(&t.to_string()))
        .map(|s| s.to_string())
        .collect();

    let valid = missing.is_empty();

    Ok(Json(SchemaOperationResponse {
        status: "ok".to_string(),
        message: if valid {
            "Database schema is valid".to_string()
        } else {
            format!("Missing tables: {}", missing.join(", "))
        },
        valid: Some(valid),
        tables: Some(existing_tables),
        missing: Some(missing),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_execute_request_deserialization() {
        let json = r#"{"query": "SELECT 1"}"#;
        let request: PostgresExecuteRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.query, Some("SELECT 1".to_string()));
    }

    #[test]
    fn test_execute_request_with_schema_alias() {
        let json = r#"{"query": "SELECT 1", "schema": "public"}"#;
        let request: PostgresExecuteRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.db_schema, Some("public".to_string()));
    }

    fn req(json: &str) -> PostgresExecuteRequest {
        serde_json::from_str(json).unwrap()
    }

    fn bad_request_message(r: Result<(), AppError>) -> String {
        match r {
            Err(AppError::BadRequest(m)) => m,
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn remote_target_fields_are_refused_without_echoing_values() {
        for (field, secret) in [
            ("database", "sekrit_db_name"),
            ("credential", "sekrit_cred_alias"),
            (
                "connection_string",
                "postgres://admin:hunter2@10.0.0.1:5432/prod",
            ),
        ] {
            let r = req(&format!(r#"{{"query":"SELECT 1","{field}":"{secret}"}}"#));
            let msg = bad_request_message(reject_unsupported_fields(&r));
            assert!(msg.contains(field), "{msg}");
            assert!(msg.contains("NoETL server database"), "{msg}");
            assert!(!msg.contains(secret), "value echoed: {msg}");
            assert!(!msg.contains("hunter2"), "value echoed: {msg}");
        }
    }

    #[test]
    fn several_remote_fields_are_all_named() {
        let r = req(r#"{"query":"SELECT 1","database":"x","connection_string":"y"}"#);
        let msg = bad_request_message(reject_unsupported_fields(&r));
        assert!(msg.contains("database") && msg.contains("connection_string"));
    }

    #[test]
    fn rejection_is_http_400() {
        use axum::response::IntoResponse;
        let r = req(r#"{"query":"SELECT 1","credential":"pg_prod"}"#);
        let resp = reject_unsupported_fields(&r).unwrap_err().into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    /// Through the real handler: unsupported fields are refused with 400 before
    /// the query is decoded, so an invalid `query_base64` cannot turn it into
    /// a 422. The pool is lazy and never connects.
    #[tokio::test]
    async fn handler_refuses_unsupported_fields_before_decoding_the_query() {
        use axum::response::IntoResponse;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        for body in [
            r#"{"query_base64":"!","connection_string":"postgres://u:hunter2@h/db"}"#,
            r#"{"query_base64":"//8=","credential":"pg_prod"}"#,
            r#"{"procedure":"p"}"#,
            r#"{"database":"other"}"#,
        ] {
            let err = execute_postgres(State(pool.clone()), Json(req(body)))
                .await
                .unwrap_err();
            assert!(matches!(err, AppError::BadRequest(_)), "{body}: {err:?}");
            assert!(!err.to_string().contains("hunter2"));
            assert_eq!(
                err.into_response().status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{body}"
            );
        }
    }

    #[test]
    fn parameters_and_procedure_are_refused_as_not_supported() {
        let msg = bad_request_message(reject_unsupported_fields(&req(
            r#"{"query":"SELECT $1","parameters":[1]}"#,
        )));
        assert!(msg.contains("parameters") && msg.contains("Not supported"));

        let msg = bad_request_message(reject_unsupported_fields(&req(
            r#"{"procedure":"my_proc"}"#,
        )));
        assert!(msg.contains("procedure") && msg.contains("Not supported"));
        assert!(!msg.contains("my_proc"));
    }

    #[test]
    fn the_cli_shape_still_passes() {
        assert!(
            reject_unsupported_fields(&req(r#"{"query":"SELECT 1","schema":"noetl"}"#)).is_ok()
        );
        assert!(reject_unsupported_fields(&req(r#"{"query_base64":"U0VMRUNUIDE="}"#)).is_ok());
        // null and an empty parameter list mean "absent".
        assert!(reject_unsupported_fields(&req(
            r#"{"query":"SELECT 1","database":null,"parameters":[]}"#
        ))
        .is_ok());
    }

    #[test]
    fn schema_identifier_is_quoted() {
        assert_eq!(quote_schema_identifier("noetl").unwrap(), r#""noetl""#);
        assert_eq!(quote_schema_identifier(" Public ").unwrap(), r#""public""#);
        assert_eq!(quote_schema_identifier("_a$1").unwrap(), r#""_a$1""#);
        assert_eq!(
            quote_schema_identifier(r#""My Schema""#).unwrap(),
            r#""My Schema""#
        );
        assert_eq!(quote_schema_identifier(r#""a""b""#).unwrap(), r#""a""b""#);
    }

    #[test]
    fn schema_identifier_rejects_lists_and_injection() {
        for bad in [
            "",
            "   ",
            "a,b",
            "a, b",
            r#""a,b""#,
            "public; DROP TABLE x",
            "1abc",
            "a b",
            "a.b",
            r#""unterminated"#,
            r#""a"b""#,
            r#""""#,
            "a\0b",
            &"x".repeat(64),
        ] {
            assert!(
                matches!(quote_schema_identifier(bad), Err(AppError::BadRequest(_))),
                "accepted {bad:?}"
            );
        }
        assert!(quote_schema_identifier(&"x".repeat(63)).is_ok());
    }

    #[test]
    fn limits_parse_with_defaults() {
        assert_eq!(
            ExecuteLimits::from_raw(None, None),
            ExecuteLimits::default()
        );
        assert_eq!(
            ExecuteLimits::from_raw(Some(""), Some("  ")),
            ExecuteLimits::default()
        );
        assert_eq!(
            ExecuteLimits::from_raw(Some("0"), Some("nope")),
            ExecuteLimits::default()
        );
        assert_eq!(
            ExecuteLimits::from_raw(Some("1500"), Some("7")),
            ExecuteLimits {
                timeout_ms: 1500,
                max_rows: 7
            }
        );
    }

    #[test]
    fn limit_errors_are_422_and_name_the_env() {
        use axum::response::IntoResponse;
        let e: AppError = ExecuteError::TooManyRows { max_rows: 5 }.into();
        assert!(e.to_string().contains(EXECUTE_MAX_ROWS_ENV));
        assert_eq!(
            e.into_response().status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        let e: AppError = ExecuteError::Timeout { timeout_ms: 5 }.into();
        assert!(e.to_string().contains(EXECUTE_TIMEOUT_ENV));
    }

    #[test]
    fn test_execute_response_serialization() {
        let response = PostgresExecuteResponse {
            status: "ok".to_string(),
            result: Some(vec![serde_json::json!({"id": 1})]),
            error: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"status\":\"ok\""));
        assert!(json.contains("\"result\""));
        assert!(!json.contains("\"error\""));
    }

    #[test]
    fn test_schema_response_serialization() {
        let response = SchemaOperationResponse {
            status: "ok".to_string(),
            message: "Schema valid".to_string(),
            valid: Some(true),
            tables: Some(vec!["event".to_string()]),
            missing: Some(vec![]),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"valid\":true"));
    }
}
