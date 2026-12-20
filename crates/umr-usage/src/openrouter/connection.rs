//! OpenRouter connection lifecycle + auth health helpers (OR-6.1).
//!
//! Connections persist only a `SecretRef` string (`environment:...` /
//! `keychain:...`), the credential kind (`inference` | `management`), optional
//! scopes/capabilities JSON and status/timestamps — **never** raw key material,
//! emails or account ids. `connect`, `status`, `rotate`, `revoke` and
//! `validate_auth` (via `GET /key`) are synchronous over
//! [`OpenRouterStore`] + [`OpenRouterClient`] and resolve credentials in memory
//! only through `umr-secrets`.
//!
//! Revocation marks the row `revoked` (clearing scopes/capabilities; the
//! `SecretRef` string is kept because the store schema requires a non-empty
//! reference, but it is inert) and subsequent `validate_auth` /
//! `credential_for_connection` calls return [`OpenRouterServiceError::Revoked`]
//! without making any network call. No automatic OpenRouter-side key deletion
//! is performed; that remains an explicit manual action.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::billing::openrouter::{
    OpenRouterAuthStatus, OpenRouterClient, OpenRouterCredential, OpenRouterCredentialResolver,
    OpenRouterEndpoint, OpenRouterKey, OpenRouterKeyKind,
};
use crate::event::is_valid_rfc3339_utc;
use crate::openrouter::{
    OpenRouterConnection, OpenRouterServiceError, OpenRouterServiceResult, OpenRouterStore,
    OPENROUTER_PROVIDER_ID,
};
use umr_core::secret::parse_secret_ref;
use umr_secrets::SecretStoreBackend;

/// Request to create/update a connection (`connect`). Raw key values in
/// `secret_ref` are rejected by validation; only `environment:`/`keychain:`
/// references are accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterConnectRequest {
    /// Optional explicit connection id (derived deterministically when absent).
    pub id: Option<String>,
    pub label: Option<String>,
    /// Compact `SecretRef` string (`environment:...` or `keychain:...`).
    pub secret_ref: String,
    /// `inference` (default) or `management`.
    pub auth_kind: String,
    /// Optional declared scopes (persisted as non-secret metadata).
    pub scopes: Vec<String>,
    /// When true, immediately validate the key with `GET /key`.
    pub validate: bool,
}

impl Default for OpenRouterConnectRequest {
    fn default() -> Self {
        Self {
            id: None,
            label: None,
            secret_ref: String::new(),
            auth_kind: "inference".to_string(),
            scopes: Vec::new(),
            validate: false,
        }
    }
}

/// Public status report for a connection. Contains only the `SecretRef`
/// string and non-secret metadata (never key material or auth headers).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterConnectionStatusReport {
    pub connection: OpenRouterConnection,
    pub id: String,
    pub provider_id: String,
    pub label: Option<String>,
    pub secret_ref: String,
    pub auth_kind: String,
    pub status: String,
    pub auth_status: Option<OpenRouterAuthStatus>,
    pub last_verified_at: Option<String>,
    pub rotated_at: Option<String>,
    pub revoked_at: Option<String>,
    pub scopes: Vec<String>,
    pub capabilities: Option<Value>,
    pub last_error: Option<String>,
    /// Informational note on revoke (external key deletion is not automatic).
    pub external_key_action: Option<String>,
    /// Always `true`: the persisted connection stores a `SecretRef`, not a key.
    pub secret_ref_only: bool,
}

impl Default for OpenRouterConnectionStatusReport {
    fn default() -> Self {
        Self {
            connection: OpenRouterConnection::default(),
            id: String::new(),
            provider_id: OPENROUTER_PROVIDER_ID.to_string(),
            label: None,
            secret_ref: String::new(),
            auth_kind: "inference".to_string(),
            status: "active".to_string(),
            auth_status: None,
            last_verified_at: None,
            rotated_at: None,
            revoked_at: None,
            scopes: Vec::new(),
            capabilities: None,
            last_error: None,
            external_key_action: None,
            secret_ref_only: true,
        }
    }
}

/// Connection lifecycle service over store + mockable client + secret backend.
pub struct OpenRouterConnectionService<'a, S: OpenRouterStore + ?Sized> {
    client: &'a OpenRouterClient,
    store: &'a S,
    backend: Arc<dyn SecretStoreBackend>,
}

impl<'a, S: OpenRouterStore + ?Sized> OpenRouterConnectionService<'a, S> {
    pub fn new(
        client: &'a OpenRouterClient,
        store: &'a S,
        backend: Arc<dyn SecretStoreBackend>,
    ) -> Self {
        Self {
            client,
            store,
            backend,
        }
    }

    /// Store a connection (`SecretRef` only, never a raw key). When
    /// `request.validate` is true, immediately runs `validate_auth` (via
    /// `GET /key`) and returns the updated auth health report.
    pub fn connect(
        &self,
        request: &OpenRouterConnectRequest,
        now: &str,
    ) -> OpenRouterServiceResult<OpenRouterConnectionStatusReport> {
        validate_now(now)?;
        let secret_ref = request.secret_ref.trim();
        if parse_secret_ref(secret_ref).is_none() {
            return Err(OpenRouterServiceError::Validation(
                "secret_ref must be an environment: or keychain: SecretRef (raw keys are never stored)"
                    .to_string(),
            ));
        }
        let auth_kind = if request.auth_kind.trim().is_empty() {
            "inference".to_string()
        } else {
            request.auth_kind.trim().to_ascii_lowercase()
        };
        let kind = parse_kind(&auth_kind)?;
        let scopes_json = if request.scopes.is_empty() {
            None
        } else {
            Some(json!(request.scopes))
        };
        let connection = OpenRouterConnection {
            id: request.id.clone().unwrap_or_default(),
            provider_id: OPENROUTER_PROVIDER_ID.to_string(),
            label: request.label.clone(),
            secret_ref: secret_ref.to_string(),
            auth_kind,
            capabilities_json: Some(capability_value(kind, None, None)),
            scopes_json,
            status: "active".to_string(),
            created_at: now.to_string(),
            last_verified_at: None,
            rotated_at: None,
            revoked_at: None,
            last_error: None,
        }
        .normalize()
        .map_err(OpenRouterServiceError::Validation)?;
        self.store
            .upsert_openrouter_connection(connection.clone())?;
        if request.validate {
            self.validate_auth(&connection.id, now)
        } else {
            Ok(status_report(connection, None))
        }
    }

    /// Read-only status report from the stored connection (no network call).
    pub fn status(
        &self,
        connection_id: &str,
    ) -> OpenRouterServiceResult<OpenRouterConnectionStatusReport> {
        let connection = self.require_connection(connection_id)?;
        Ok(status_report(connection, None))
    }

    /// List all connections as safe status reports (no network calls).
    pub fn list_statuses(&self) -> OpenRouterServiceResult<Vec<OpenRouterConnectionStatusReport>> {
        Ok(self
            .store
            .list_openrouter_connections()?
            .into_iter()
            .map(|conn| status_report(conn, None))
            .collect())
    }

    /// Validate auth via `GET /key`: resolves the `SecretRef` from `umr-secrets`
    /// and updates `status`, `last_verified_at`, capabilities/auth status and a
    /// sanitized `last_error`. Missing/expired/401/403 become typed
    /// `AuthStatus` values in the returned report (never an error string with
    /// credential material). Revoked connections return `Revoked` without any
    /// network call.
    pub fn validate_auth(
        &self,
        connection_id: &str,
        now: &str,
    ) -> OpenRouterServiceResult<OpenRouterConnectionStatusReport> {
        validate_now(now)?;
        let mut connection = self.require_connection(connection_id)?;
        if connection.status == "revoked" {
            return Err(OpenRouterServiceError::Revoked);
        }
        let kind = parse_kind(&connection.auth_kind)?;
        let reference = parse_secret_ref(&connection.secret_ref).ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "connection secret_ref is not a valid SecretRef".to_string(),
            )
        })?;
        let resolver = OpenRouterCredentialResolver::new(self.backend.clone())
            .with_refs(vec![reference])
            .with_kind(kind);
        let credential = match resolver.resolve() {
            Ok(credential) => credential,
            Err(err) => {
                let auth_status = err.auth_status();
                let status = match auth_status {
                    OpenRouterAuthStatus::Expired => "expired",
                    _ => "auth_error",
                };
                connection.status = status.to_string();
                connection.last_error = Some(err.message().to_string());
                connection.capabilities_json =
                    Some(capability_value(kind, Some(auth_status), None));
                self.store
                    .upsert_openrouter_connection(connection.clone())?;
                return Ok(status_report(connection, None));
            }
        };
        match self.client.get_key(&credential) {
            Ok(key) => {
                connection.status = "active".to_string();
                connection.last_verified_at = Some(now.to_string());
                connection.last_error = None;
                connection.capabilities_json = Some(capability_value(
                    kind,
                    Some(OpenRouterAuthStatus::Ok),
                    Some(&key),
                ));
                self.store
                    .upsert_openrouter_connection(connection.clone())?;
                Ok(status_report(connection, None))
            }
            Err(err) => {
                if let Some(auth_status) = err.auth_status() {
                    connection.status = "auth_error".to_string();
                    connection.last_error = Some(err.to_string());
                    connection.capabilities_json =
                        Some(capability_value(kind, Some(auth_status), None));
                    self.store
                        .upsert_openrouter_connection(connection.clone())?;
                    Ok(status_report(connection, None))
                } else {
                    connection.last_error = Some(err.to_string());
                    self.store
                        .upsert_openrouter_connection(connection.clone())?;
                    Err(OpenRouterServiceError::from_api(err))
                }
            }
        }
    }

    /// Rotate a connection to a new `SecretRef`, record `rotated_at`, clear the
    /// old verification state and re-validate auth immediately. Revoked
    /// connections cannot be rotated (connect a new connection instead).
    pub fn rotate(
        &self,
        connection_id: &str,
        new_secret_ref: &str,
        now: &str,
    ) -> OpenRouterServiceResult<OpenRouterConnectionStatusReport> {
        validate_now(now)?;
        let mut connection = self.require_connection(connection_id)?;
        if connection.status == "revoked" {
            return Err(OpenRouterServiceError::Revoked);
        }
        let new_ref = new_secret_ref.trim();
        if parse_secret_ref(new_ref).is_none() {
            return Err(OpenRouterServiceError::Validation(
                "new secret_ref must be an environment: or keychain: SecretRef".to_string(),
            ));
        }
        let kind = parse_kind(&connection.auth_kind)?;
        connection.secret_ref = new_ref.to_string();
        connection.status = "active".to_string();
        connection.rotated_at = Some(now.to_string());
        connection.last_verified_at = None;
        connection.last_error = None;
        connection.capabilities_json = Some(capability_value(kind, None, None));
        self.store
            .upsert_openrouter_connection(connection.clone())?;
        self.validate_auth(connection_id, now)
    }

    /// Revoke a connection: clear scopes/capabilities, mark `revoked` and set
    /// `revoked_at`. Subsequent `validate_auth`/`rotate`/`credential_for_
    /// connection` calls return `Revoked` and make no network calls. No
    /// OpenRouter-side key deletion is performed automatically.
    pub fn revoke(
        &self,
        connection_id: &str,
        now: &str,
    ) -> OpenRouterServiceResult<OpenRouterConnectionStatusReport> {
        validate_now(now)?;
        let mut connection = self.require_connection(connection_id)?;
        if connection.status != "revoked" {
            connection.status = "revoked".to_string();
            connection.revoked_at = Some(now.to_string());
        }
        connection.last_error = None;
        connection.capabilities_json = None;
        connection.scopes_json = None;
        self.store
            .upsert_openrouter_connection(connection.clone())?;
        Ok(status_report(
            connection,
            Some(
                "revoked locally; no automatic OpenRouter-side key deletion was performed — disable/delete the key in OpenRouter if required"
                    .to_string(),
            ),
        ))
    }

    /// Resolve an in-memory credential for a connection to use with other
    /// service calls. Returns `Revoked` for revoked connections (never touches
    /// the network); auth/secret errors are fixed safe messages.
    pub fn credential_for_connection(
        &self,
        connection_id: &str,
    ) -> OpenRouterServiceResult<OpenRouterCredential> {
        let connection = self.require_connection(connection_id)?;
        if connection.status == "revoked" {
            return Err(OpenRouterServiceError::Revoked);
        }
        let kind = parse_kind(&connection.auth_kind)?;
        let reference = parse_secret_ref(&connection.secret_ref).ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "connection secret_ref is not a valid SecretRef".to_string(),
            )
        })?;
        let resolver = OpenRouterCredentialResolver::new(self.backend.clone())
            .with_refs(vec![reference])
            .with_kind(kind);
        resolver
            .resolve()
            .map_err(|err| OpenRouterServiceError::Auth(err.message().to_string()))
    }

    fn require_connection(
        &self,
        connection_id: &str,
    ) -> OpenRouterServiceResult<OpenRouterConnection> {
        self.store
            .get_openrouter_connection(connection_id)?
            .ok_or_else(|| OpenRouterServiceError::ConnectionNotFound(connection_id.to_string()))
    }
}

fn validate_now(now: &str) -> OpenRouterServiceResult<()> {
    if !is_valid_rfc3339_utc(now) {
        return Err(OpenRouterServiceError::Validation(
            "now must be an RFC3339 UTC timestamp".to_string(),
        ));
    }
    Ok(())
}

fn parse_kind(auth_kind: &str) -> OpenRouterServiceResult<OpenRouterKeyKind> {
    match auth_kind.trim().to_ascii_lowercase().as_str() {
        "inference" => Ok(OpenRouterKeyKind::Inference),
        "management" => Ok(OpenRouterKeyKind::Management),
        _ => Err(OpenRouterServiceError::Validation(
            "auth_kind must be 'inference' or 'management'".to_string(),
        )),
    }
}

fn capability_value(
    kind: OpenRouterKeyKind,
    auth_status: Option<OpenRouterAuthStatus>,
    key: Option<&OpenRouterKey>,
) -> Value {
    let endpoints = json!({
        "generation": OpenRouterEndpoint::Generation.accepts_kind(kind),
        "activity": OpenRouterEndpoint::Activity.accepts_kind(kind),
        "credits": OpenRouterEndpoint::Credits.accepts_kind(kind),
        "key": OpenRouterEndpoint::Key.accepts_kind(kind),
        "analytics_meta": OpenRouterEndpoint::AnalyticsMeta.accepts_kind(kind),
        "analytics_query": OpenRouterEndpoint::AnalyticsQuery.accepts_kind(kind),
    });
    let mut map = Map::new();
    map.insert("key_kind".to_string(), json!(kind.as_str()));
    map.insert("endpoints".to_string(), endpoints);
    if let Some(status) = auth_status {
        map.insert("auth_status".to_string(), json!(status.as_str()));
    }
    if let Some(key) = key {
        if let Some(flag) = key.is_management_key {
            map.insert("is_management_key".to_string(), json!(flag));
        }
        if let Some(flag) = key.is_provisioning_key {
            map.insert("is_provisioning_key".to_string(), json!(flag));
        }
        if let Some(flag) = key.is_free_tier {
            map.insert("is_free_tier".to_string(), json!(flag));
        }
    }
    Value::Object(map)
}

fn scopes_from_connection(connection: &OpenRouterConnection) -> Vec<String> {
    connection
        .scopes_json
        .as_ref()
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn stored_auth_status(connection: &OpenRouterConnection) -> Option<OpenRouterAuthStatus> {
    if connection.status == "revoked" {
        return None;
    }
    if let Some(status) = connection
        .capabilities_json
        .as_ref()
        .and_then(|caps| caps.get("auth_status"))
        .and_then(Value::as_str)
        .and_then(OpenRouterAuthStatus::parse_str)
    {
        return Some(status);
    }
    match connection.status.as_str() {
        "expired" => Some(OpenRouterAuthStatus::Expired),
        _ => None,
    }
}

fn status_report(
    connection: OpenRouterConnection,
    external_key_action: Option<String>,
) -> OpenRouterConnectionStatusReport {
    let auth_status = stored_auth_status(&connection);
    let scopes = scopes_from_connection(&connection);
    OpenRouterConnectionStatusReport {
        id: connection.id.clone(),
        provider_id: connection.provider_id.clone(),
        label: connection.label.clone(),
        secret_ref: connection.secret_ref.clone(),
        auth_kind: connection.auth_kind.clone(),
        status: connection.status.clone(),
        auth_status,
        last_verified_at: connection.last_verified_at.clone(),
        rotated_at: connection.rotated_at.clone(),
        revoked_at: connection.revoked_at.clone(),
        scopes,
        capabilities: connection.capabilities_json.clone(),
        last_error: connection.last_error.clone(),
        external_key_action,
        secret_ref_only: true,
        connection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::test_support::{FakeStore, MockHttp};
    use crate::openrouter::OpenRouterStore;
    use std::sync::Arc;
    use umr_core::secret::SecretStore;
    use umr_secrets::{InMemorySecretStore, SecretStoreBackend};

    const FIX_KEY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_key.json");
    const SECRET_CANARY: &str = "sk-or-v1-CONNECTION_CANARY_NEVER_LEAK_9f3a";
    const ROTATED_CANARY: &str = "sk-or-v1-CONNECTION_ROTATED_CANARY_7b2c";
    const EMAIL_CANARY: &str = "canary-user@example.invalid";

    fn backend_with(entries: &[(&str, &str)]) -> Arc<InMemorySecretStore> {
        let backend = Arc::new(InMemorySecretStore::new());
        for (key, value) in entries {
            SecretStoreBackend::write(backend.as_ref(), SecretStore::Keychain, key, value).unwrap();
        }
        backend
    }

    #[test]
    fn t_or_20_21_connection_ref_only_validate_rotate_revoke_no_secret_leaks() {
        let backend = backend_with(&[
            ("umr/test/conn", SECRET_CANARY),
            ("umr/test/conn-rotated", ROTATED_CANARY),
        ]);
        let http = Arc::new(MockHttp::new());
        http.add_persistent("/key", 200, FIX_KEY);
        let client = OpenRouterClient::new(http.clone());
        let store = FakeStore::new();
        let svc = OpenRouterConnectionService::new(&client, &store, backend.clone());

        // Raw key rejected; only SecretRef accepted.
        let raw = OpenRouterConnectRequest {
            secret_ref: SECRET_CANARY.to_string(),
            ..OpenRouterConnectRequest::default()
        };
        assert!(svc.connect(&raw, "2026-12-20T10:00:00Z").is_err());

        // Connect stores ref only; validate via /key.
        let report = svc
            .connect(
                &OpenRouterConnectRequest {
                    id: Some("conn-1".into()),
                    label: Some("Test".into()),
                    secret_ref: "keychain:umr/test/conn".into(),
                    auth_kind: "management".into(),
                    scopes: vec!["activity:read".into(), "analytics:read".into()],
                    validate: true,
                },
                "2026-12-20T10:00:00Z",
            )
            .unwrap();
        assert_eq!(report.id, "conn-1");
        assert_eq!(report.status, "active");
        assert_eq!(report.auth_status, Some(OpenRouterAuthStatus::Ok));
        assert_eq!(
            report.last_verified_at.as_deref(),
            Some("2026-12-20T10:00:00Z")
        );
        assert_eq!(report.scopes, vec!["activity:read", "analytics:read"]);
        assert!(report.secret_ref_only);
        assert_eq!(report.secret_ref, "keychain:umr/test/conn");
        let stored = store.get_openrouter_connection("conn-1").unwrap().unwrap();
        assert_eq!(stored.secret_ref, "keychain:umr/test/conn");
        let serialized = serde_json::to_string(&stored).unwrap();
        assert!(!serialized.contains(SECRET_CANARY));
        assert!(!serialized.contains(EMAIL_CANARY));
        assert!(!serde_json::to_string(&report)
            .unwrap()
            .contains(SECRET_CANARY));
        assert_eq!(http.requests().len(), 1);
        assert!(http.requests()[0]
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v.contains(SECRET_CANARY)));

        // Status is read-only, no additional network call.
        let status = svc.status("conn-1").unwrap();
        assert_eq!(status.auth_status, Some(OpenRouterAuthStatus::Ok));
        assert_eq!(
            status.last_verified_at.as_deref(),
            Some("2026-12-20T10:00:00Z")
        );
        assert_eq!(http.requests().len(), 1);

        // Rotate to new SecretRef: new credential used, rotated_at set,
        // last_verified_at updated, old canary absent from stored row/report.
        let rotated = svc
            .rotate(
                "conn-1",
                "keychain:umr/test/conn-rotated",
                "2026-12-20T11:00:00Z",
            )
            .unwrap();
        assert_eq!(rotated.secret_ref, "keychain:umr/test/conn-rotated");
        assert_eq!(rotated.rotated_at.as_deref(), Some("2026-12-20T11:00:00Z"));
        assert_eq!(
            rotated.last_verified_at.as_deref(),
            Some("2026-12-20T11:00:00Z")
        );
        assert_eq!(rotated.auth_status, Some(OpenRouterAuthStatus::Ok));
        let last = http.requests().last().cloned().unwrap();
        assert!(last
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v.contains(ROTATED_CANARY)));
        let stored_after = store.get_openrouter_connection("conn-1").unwrap().unwrap();
        let json_after = serde_json::to_string(&stored_after).unwrap();
        assert!(!json_after.contains(SECRET_CANARY));
        assert!(!json_after.contains(ROTATED_CANARY));

        // Revoke blocks credential/validate/rotate without a network call.
        let revoked = svc.revoke("conn-1", "2026-12-20T12:00:00Z").unwrap();
        assert_eq!(revoked.status, "revoked");
        assert_eq!(revoked.revoked_at.as_deref(), Some("2026-12-20T12:00:00Z"));
        assert!(revoked.external_key_action.is_some());
        assert!(revoked.capabilities.is_none());
        assert!(revoked.scopes.is_empty());
        let requests_before = http.requests().len();
        assert_eq!(
            svc.validate_auth("conn-1", "2026-12-20T12:05:00Z")
                .unwrap_err(),
            OpenRouterServiceError::Revoked
        );
        assert_eq!(
            svc.credential_for_connection("conn-1").unwrap_err(),
            OpenRouterServiceError::Revoked
        );
        assert_eq!(
            svc.rotate("conn-1", "keychain:umr/test/conn", "2026-12-20T12:05:00Z")
                .unwrap_err(),
            OpenRouterServiceError::Revoked
        );
        assert_eq!(http.requests().len(), requests_before);
        let revoked_row = store.get_openrouter_connection("conn-1").unwrap().unwrap();
        assert_eq!(revoked_row.status, "revoked");
        let revoked_json = serde_json::to_string(&revoked_row).unwrap();
        assert!(!revoked_json.contains(SECRET_CANARY));
        assert!(!revoked_json.contains(ROTATED_CANARY));
        assert!(!revoked_json.contains(EMAIL_CANARY));
    }

    #[test]
    fn t_or_22_23_auth_status_missing_unauthorized_insufficient_scope() {
        let backend = backend_with(&[("umr/test/conn", SECRET_CANARY)]);
        let client_ok_http = Arc::new(MockHttp::new());
        client_ok_http.add_persistent("/key", 200, FIX_KEY);
        let client = OpenRouterClient::new(client_ok_http);
        let store = FakeStore::new();
        let svc = OpenRouterConnectionService::new(&client, &store, backend.clone());

        // Missing secret -> Missing auth status, no HTTP call; safe error.
        let missing = svc
            .connect(
                &OpenRouterConnectRequest {
                    id: Some("conn-missing".into()),
                    secret_ref: "keychain:umr/test/absent".into(),
                    validate: true,
                    ..OpenRouterConnectRequest::default()
                },
                "2026-12-20T10:00:00Z",
            )
            .unwrap();
        assert_eq!(missing.auth_status, Some(OpenRouterAuthStatus::Missing));
        assert_eq!(missing.status, "auth_error");
        assert!(missing.last_error.is_some());
        assert!(!missing.last_error.unwrap().contains(SECRET_CANARY));

        // 401 -> Unauthorized.
        let http_401 = Arc::new(MockHttp::new());
        http_401.add_persistent("/key", 401, r#"{"error":{"message":"nope"}}"#);
        let client_401 = OpenRouterClient::new(http_401);
        let svc_401 = OpenRouterConnectionService::new(&client_401, &store, backend.clone());
        let unauth = svc_401
            .connect(
                &OpenRouterConnectRequest {
                    id: Some("conn-401".into()),
                    secret_ref: "keychain:umr/test/conn".into(),
                    validate: true,
                    ..OpenRouterConnectRequest::default()
                },
                "2026-12-20T10:00:00Z",
            )
            .unwrap();
        assert_eq!(unauth.auth_status, Some(OpenRouterAuthStatus::Unauthorized));
        assert_eq!(unauth.status, "auth_error");
        assert!(!serde_json::to_string(&unauth)
            .unwrap()
            .contains(SECRET_CANARY));

        // 403 -> InsufficientScope.
        let http_403 = Arc::new(MockHttp::new());
        http_403.add_persistent("/key", 403, r#"{"error":{"message":"scope"}}"#);
        let client_403 = OpenRouterClient::new(http_403);
        let svc_403 = OpenRouterConnectionService::new(&client_403, &store, backend);
        let scope = svc_403
            .connect(
                &OpenRouterConnectRequest {
                    id: Some("conn-403".into()),
                    secret_ref: "keychain:umr/test/conn".into(),
                    auth_kind: "management".into(),
                    validate: true,
                    ..OpenRouterConnectRequest::default()
                },
                "2026-12-20T10:00:00Z",
            )
            .unwrap();
        assert_eq!(
            scope.auth_status,
            Some(OpenRouterAuthStatus::InsufficientScope)
        );
        assert_eq!(scope.status, "auth_error");
        assert!(!serde_json::to_string(&scope)
            .unwrap()
            .contains(SECRET_CANARY));
        // Management connection resolves credential kind management.
        let cred = svc_403.credential_for_connection("conn-403").unwrap();
        assert_eq!(cred.key_kind(), OpenRouterKeyKind::Management);
    }
}
