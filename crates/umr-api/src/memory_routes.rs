//! Stage 1 ArcadeDB integration management routes (`/api/v1/arcadedb/*`,
//! `/api/v1/memory/*`). Management API only (`umr-api`); never on `umr serve`.

use std::path::PathBuf;

use serde_json::Value;

use umr_memory::{
    check_status, import_paths, looks_unredacted_log, migrate, query_memory, ImportOptions,
    MemoryError,
};

use crate::{parse_json_body, require_confirm, Api, ApiError, HttpRequest};

impl Api {
    /// `GET /api/v1/arcadedb/status` — explicit ArcadeDB status report.
    pub(crate) fn arcadedb_status(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let report = check_status(&reg.settings.arcadedb, self.secrets_backend.as_ref());
        serde_json::to_value(&report)
            .map_err(|e| ApiError::internal(format!("failed to serialize status: {e}")))
    }

    /// `POST /api/v1/memory/migrate` — confirm-gated schema bootstrap.
    pub(crate) fn memory_migrate(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let create_db = optional_bool(&body, "create_db")?.unwrap_or(false);
        let reg = self.load_or_new()?;
        let report = migrate(
            &reg.settings.arcadedb,
            self.secrets_backend.as_ref(),
            create_db,
        )
        .map_err(map_memory_error)?;
        serde_json::to_value(&report)
            .map_err(|e| ApiError::internal(format!("failed to serialize migration report: {e}")))
    }

    /// `POST /api/v1/memory/import` — confirm-gated import of files.
    pub(crate) fn memory_import(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let reg = self.load_or_new()?;
        let paths = parse_paths(&body)?;
        let confirm_unredacted = optional_bool(&body, "confirm_unredacted")?.unwrap_or(false);
        if !confirm_unredacted && paths.iter().any(|p| looks_unredacted_log(p)) {
            return Err(ApiError::bad_request(
                "input path looks like an unredacted agent session log; redact it first and pass confirm_unredacted: true",
            ));
        }
        let auto_migrate = optional_bool(&body, "auto_migrate")?.unwrap_or(true);
        let report = import_paths(
            &reg.settings.arcadedb,
            self.secrets_backend.as_ref(),
            &paths,
            ImportOptions { auto_migrate },
        )
        .map_err(map_memory_error)?;
        serde_json::to_value(&report)
            .map_err(|e| ApiError::internal(format!("failed to serialize import report: {e}")))
    }

    /// `POST /api/v1/memory/query` — Stage 1b BM25 query.
    pub(crate) fn memory_query(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let query = required_string(&body, "query")?;
        let limit = match body.get("limit") {
            None | Some(Value::Null) => 10usize,
            Some(value) => value
                .as_u64()
                .filter(|n| (1..=100).contains(n))
                .map(|n| n as usize)
                .ok_or_else(|| {
                    ApiError::bad_request("field 'limit' must be an integer between 1 and 100")
                })?,
        };
        let reg = self.load_or_new()?;
        let response = query_memory(
            &reg.settings.arcadedb,
            self.secrets_backend.as_ref(),
            &query,
            limit,
        )
        .map_err(map_memory_error)?;
        serde_json::to_value(&response)
            .map_err(|e| ApiError::internal(format!("failed to serialize query response: {e}")))
    }
}

fn parse_paths(body: &Value) -> Result<Vec<PathBuf>, ApiError> {
    if let Some(value) = body.get("paths") {
        let array = value
            .as_array()
            .ok_or_else(|| ApiError::bad_request("field 'paths' must be an array of strings"))?;
        let paths: Vec<PathBuf> = array
            .iter()
            .map(|item| {
                item.as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        ApiError::bad_request("field 'paths' must contain non-empty strings")
                    })
            })
            .collect::<Result<_, _>>()?;
        if paths.is_empty() {
            return Err(ApiError::bad_request(
                "field 'paths' must contain at least one path",
            ));
        }
        return Ok(paths);
    }
    if let Some(value) = body.get("path") {
        let path = value
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| ApiError::bad_request("field 'path' must be a non-empty string"))?;
        return Ok(vec![path]);
    }
    Err(ApiError::bad_request(
        "missing input path: supply 'path' or 'paths'",
    ))
}

fn required_string(body: &Value, field: &str) -> Result<String, ApiError> {
    body.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ApiError::bad_request(format!("field '{field}' must be a non-empty string")))
}

fn optional_bool(body: &Value, field: &str) -> Result<Option<bool>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a boolean"
        ))),
    }
}

fn map_memory_error(err: MemoryError) -> ApiError {
    match err {
        MemoryError::Disabled => ApiError::new(
            409,
            "arcadedb_disabled",
            "ArcadeDB is disabled in settings.arcadedb",
        ),
        MemoryError::Config(_) | MemoryError::Validation(_) => {
            ApiError::bad_request(err.to_string())
        }
        MemoryError::Secret(_) => ApiError::internal(err.to_string()),
        MemoryError::DatabaseMissing(db) => ApiError::conflict(format!(
            "ArcadeDB database '{db}' does not exist; run `umr memory migrate --create-db --yes` first"
        )),
        MemoryError::AuthFailed => ApiError::new(
            502,
            "arcadedb_auth_failed",
            "ArcadeDB authentication failed",
        ),
        MemoryError::Unreachable(_) | MemoryError::Timeout(_) => {
            ApiError::new(503, "arcadedb_unavailable", err.to_string())
        }
        MemoryError::Http { .. } | MemoryError::Protocol(_) | MemoryError::Io(_) => {
            ApiError::new(502, "arcadedb_error", err.to_string())
        }
    }
}
