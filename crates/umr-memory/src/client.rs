//! Blocking HTTP client for the Stage 1 ArcadeDB integration.

use std::fmt;
use std::time::Duration;

use reqwest::blocking::Client;
use serde_json::{json, Map, Value};
use umr_core::registry::{ArcadedbSettings, ArcadedbTimeouts};
use umr_secrets::resolve_secret;
use umr_secrets::SecretStoreBackend;

use crate::error::MemoryError;

/// Resolved ArcadeDB connection (never exposes the password in Debug).
pub struct ArcadedbClient {
    base_url: String,
    database: String,
    username: String,
    password: String,
    http: Client,
    timeouts: ArcadedbTimeouts,
}

impl fmt::Debug for ArcadedbClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArcadedbClient")
            .field("base_url", &self.base_url)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("timeouts", &self.timeouts)
            .finish()
    }
}

impl ArcadedbClient {
    /// Validate settings, resolve the secret, and build a blocking HTTP client.
    pub fn from_settings(
        settings: &ArcadedbSettings,
        secrets: &dyn SecretStoreBackend,
    ) -> Result<Self, MemoryError> {
        if !settings.enabled {
            return Err(MemoryError::Disabled);
        }
        let problems = settings.validate();
        if !problems.is_empty() {
            return Err(MemoryError::Config(problems.join("; ")));
        }
        let password = resolve_secret(secrets, &settings.password_ref)
            .map_err(|err| MemoryError::Secret(err.to_string()))?;
        let http = Client::builder()
            .pool_max_idle_per_host(settings.max_connections as usize)
            .build()
            .map_err(|err| MemoryError::Protocol(format!("failed to build HTTP client: {err}")))?;
        Ok(Self {
            base_url: settings.base_url.trim_end_matches('/').to_string(),
            database: settings.database.clone(),
            username: settings.username.clone(),
            password,
            http,
            timeouts: settings.timeouts.clone(),
        })
    }

    /// Database name.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Configured timeouts.
    pub fn timeouts(&self) -> &ArcadedbTimeouts {
        &self.timeouts
    }

    /// Health/status timeout in milliseconds.
    pub fn health_ms(&self) -> u32 {
        self.timeouts.health_ms
    }

    /// Retrieval timeout in milliseconds.
    pub fn query_ms(&self) -> u32 {
        self.timeouts.query_ms
    }

    /// Import/migration timeout in milliseconds.
    pub fn batch_ms(&self) -> u32 {
        self.timeouts.batch_ms
    }

    /// Run a SQL command via `POST /api/v1/command/<db>` (no retries).
    pub fn command(
        &self,
        sql: &str,
        params: Option<Value>,
        timeout_ms: u32,
    ) -> Result<Value, MemoryError> {
        self.command_inner(sql, params, timeout_ms, 0)
    }

    /// Run a SQL command with transient-error retries (import/migration).
    pub fn command_retry(
        &self,
        sql: &str,
        params: Option<Value>,
        timeout_ms: u32,
    ) -> Result<Value, MemoryError> {
        self.command_inner(sql, params, timeout_ms, 3)
    }

    /// Run a read-only SQL query via `POST /api/v1/query/<db>` (no retries).
    pub fn query(
        &self,
        sql: &str,
        params: Option<Value>,
        timeout_ms: u32,
    ) -> Result<Value, MemoryError> {
        let body = build_sql_body(sql, params);
        let path = format!("/api/v1/query/{}", self.database);
        self.request_json(reqwest::Method::POST, &path, Some(&body), timeout_ms, 0)
    }

    fn command_inner(
        &self,
        sql: &str,
        params: Option<Value>,
        timeout_ms: u32,
        retries: u32,
    ) -> Result<Value, MemoryError> {
        let body = build_sql_body(sql, params);
        let path = format!("/api/v1/command/{}", self.database);
        self.request_json(
            reqwest::Method::POST,
            &path,
            Some(&body),
            timeout_ms,
            retries,
        )
    }

    /// Fetch server version (best-effort; `None` if unavailable).
    pub fn server_version(&self) -> Option<String> {
        let value = self
            .request_json(
                reqwest::Method::GET,
                "/api/v1/server",
                None,
                self.health_ms(),
                0,
            )
            .ok()?;
        value
            .get("version")
            .or_else(|| value.get("serverVersion"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// Create the configured database if it does not already exist.
    pub fn create_database(&self) -> Result<(), MemoryError> {
        let body = json!({"command": format!("create database {}", self.database)});
        match self.request_json(
            reqwest::Method::POST,
            "/api/v1/server",
            Some(&body),
            self.batch_ms(),
            1,
        ) {
            Ok(_) => Ok(()),
            Err(MemoryError::Http { message, .. })
                if message.to_ascii_lowercase().contains("already exist") =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout_ms: u32,
        retries: u32,
    ) -> Result<Value, MemoryError> {
        let url = format!("{}{}", self.base_url, path);
        let mut attempt = 0u32;
        loop {
            let result = self.request_once(&method, &url, body, timeout_ms);
            match result {
                Ok(value) => return Ok(value),
                Err(err) if attempt < retries && is_retryable(&err) => {
                    let delay_ms = 50u64.saturating_mul(1u64 << attempt.min(5));
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    attempt += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn request_once(
        &self,
        method: &reqwest::Method,
        url: &str,
        body: Option<&Value>,
        timeout_ms: u32,
    ) -> Result<Value, MemoryError> {
        let mut req = self
            .http
            .request(method.clone(), url)
            .basic_auth(&self.username, Some(&self.password))
            .timeout(Duration::from_millis(timeout_ms as u64));
        if let Some(body) = body {
            let payload = serde_json::to_vec(body).map_err(|err| {
                MemoryError::Protocol(format!("failed to serialize request body: {err}"))
            })?;
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(payload);
        }
        let resp = match req.send() {
            Ok(resp) => resp,
            Err(err) => {
                if err.is_timeout() {
                    return Err(MemoryError::Timeout("request timed out".to_string()));
                }
                let clean = err.without_url();
                return Err(MemoryError::Unreachable(clean.to_string()));
            }
        };
        let status = resp.status();
        let status_code = status.as_u16();
        let text = match resp.text() {
            Ok(text) => text,
            Err(err) => {
                if err.is_timeout() {
                    return Err(MemoryError::Timeout(
                        "reading response timed out".to_string(),
                    ));
                }
                return Err(MemoryError::Unreachable(err.without_url().to_string()));
            }
        };
        if status_code == 401 || status_code == 403 {
            return Err(MemoryError::AuthFailed);
        }
        if !status.is_success() {
            let message = extract_error_message(&text);
            if is_database_missing(status_code, &message) {
                return Err(MemoryError::DatabaseMissing(self.database.clone()));
            }
            return Err(MemoryError::Http {
                status: status_code,
                message,
            });
        }
        if text.trim().is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        serde_json::from_str(&text)
            .map_err(|err| MemoryError::Protocol(format!("invalid JSON response: {err}")))
    }
}

fn build_sql_body(sql: &str, params: Option<Value>) -> Value {
    let mut map = Map::new();
    map.insert("language".to_string(), Value::String("sql".to_string()));
    map.insert("command".to_string(), Value::String(sql.to_string()));
    if let Some(params) = params {
        if !params.is_null() {
            map.insert("params".to_string(), params);
        }
    }
    Value::Object(map)
}

fn is_retryable(err: &MemoryError) -> bool {
    match err {
        MemoryError::Unreachable(_) | MemoryError::Timeout(_) => true,
        MemoryError::Http { status, .. } => matches!(status, 502..=504),
        _ => false,
    }
}

fn is_database_missing(status: u16, message: &str) -> bool {
    if status == 404 {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("database")
        && (lower.contains("not found")
            || lower.contains("not exist")
            || lower.contains("does not exist")
            || lower.contains("unknown database"))
}

fn extract_error_message(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let mut parts: Vec<String> = Vec::new();
        for key in ["error", "message", "detail", "exception"] {
            if let Some(text) = value.get(key).and_then(Value::as_str) {
                let text = text.trim();
                if !text.is_empty() && !parts.iter().any(|p| p == text) {
                    parts.push(text.to_string());
                }
            }
        }
        if !parts.is_empty() {
            let joined = parts.join(": ");
            return joined.chars().take(800).collect();
        }
    }
    trimmed.chars().take(800).collect()
}
