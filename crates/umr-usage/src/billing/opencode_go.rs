//! OpenCode Go billing adapter (Inc-2: USAGE-2.1, USAGE-2.2, USAGE-2.3).
//!
//! Polls `GET https://opencode.ai/inference/go/v1/usage` and
//! `GET https://opencode.ai/inference/go/v1/models` through the mockable
//! [`BillingHttp`] trait, resolves credentials via [`CredentialResolver`]
//! (`umr-secrets` environment/keychain refs first, read-only console OAuth
//! fallback), maps auth/HTTP failures to secret-free [`AdapterHealth`] status,
//! and converts window responses into deterministically keyed
//! [`AllowanceSnapshot`]s.
//!
//! Observed usage response schema (2026-12-20 probe, sanitized fixture):
//! `{"usage":{"rolling":{"status":"ok","percent":16,"resetsAt":"..."},
//! "weekly":{...},"monthly":{...}}}` — window `rolling` maps to canonical
//! [`AllowanceWindow::Rolling5h`]; `status` is a preserved free-form string;
//! `percent` is consumed percent; `resetsAt` is RFC3339 UTC.

use crate::billing::credentials::{
    scrub_secret, AuthStatus, CredentialResolver, ResolvedCredential,
};
use crate::billing::plan_metadata::parse_plan_metadata;
use crate::billing::{
    BillingCapabilities, BillingError, BillingHttp, PlanMetadata, ProviderBillingAdapter,
};
use crate::event::{is_valid_rfc3339_utc, now_rfc3339_utc, AllowanceSnapshot, AllowanceWindow};
use crate::health::AdapterHealth;
use crate::ingest::prepare_allowance_snapshot;
use crate::UsageError;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Canonical provider/adapter id.
pub const OPENCODE_GO_PROVIDER_ID: &str = "opencode-go";
/// Adapter id stamped on snapshots/health.
pub const OPENCODE_GO_ADAPTER_ID: &str = "opencode-go";
/// Versioned billing adapter schema id.
pub const OPENCODE_GO_BILLING_SCHEMA_VERSION: &str = "opencode-go-billing-v1";
/// Usage endpoint.
pub const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
/// Models / plan metadata endpoint.
pub const OPENCODE_GO_MODELS_URL: &str = "https://opencode.ai/inference/go/v1/models";
/// Default poll interval (5 minutes).
pub const OPENCODE_GO_POLL_INTERVAL_SECS: u64 = 300;

/// Outcome of one allowance poll including secret-free health.
#[derive(Debug, Clone, PartialEq)]
pub struct AllowancePollResult {
    pub snapshots: Vec<AllowanceSnapshot>,
    pub health: AdapterHealth,
    pub error: Option<BillingError>,
}

/// Concrete OpenCode Go provider billing adapter.
pub struct OpenCodeGoBillingAdapter {
    provider_id: String,
    usage_url: String,
    models_url: String,
    resolver: CredentialResolver,
    poll_interval: Duration,
}

/// Alias matching the crate's `OpencodeGo*` naming style.
pub type OpencodeGoBillingAdapter = OpenCodeGoBillingAdapter;

impl OpenCodeGoBillingAdapter {
    /// Build an adapter with default endpoints and poll interval.
    pub fn new(resolver: CredentialResolver) -> Self {
        Self {
            provider_id: OPENCODE_GO_PROVIDER_ID.to_string(),
            usage_url: OPENCODE_GO_USAGE_URL.to_string(),
            models_url: OPENCODE_GO_MODELS_URL.to_string(),
            resolver,
            poll_interval: Duration::from_secs(OPENCODE_GO_POLL_INTERVAL_SECS),
        }
    }

    /// Override endpoints (tests / proxies).
    pub fn with_urls(
        mut self,
        usage_url: impl Into<String>,
        models_url: impl Into<String>,
    ) -> Self {
        self.usage_url = usage_url.into();
        self.models_url = models_url.into();
        self
    }

    /// Override the poll interval.
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Access the configured credential resolver.
    pub fn resolver(&self) -> &CredentialResolver {
        &self.resolver
    }

    pub fn usage_url(&self) -> &str {
        &self.usage_url
    }

    pub fn models_url(&self) -> &str {
        &self.models_url
    }

    /// Poll the usage endpoint once at a caller-supplied observation time,
    /// returning snapshots plus secret-free health. Never panics on missing,
    /// expired or rejected credentials.
    pub fn poll_once(&self, http: &dyn BillingHttp, observed_at: &str) -> AllowancePollResult {
        let mut health =
            AdapterHealth::new(OPENCODE_GO_ADAPTER_ID, OPENCODE_GO_BILLING_SCHEMA_VERSION);
        let credential = match self.resolver.resolve() {
            Ok(credential) => credential,
            Err(err) => {
                let status = err.auth_status();
                health.auth_status = Some(status.as_str().to_string());
                health.status = Some("degraded".to_string());
                health.record_error(observed_at, err.message());
                return AllowancePollResult {
                    snapshots: Vec::new(),
                    health,
                    error: Some(BillingError::Auth(err.message().to_string())),
                };
            }
        };

        let headers = credential.bearer_headers();
        let response = match http.get(&self.usage_url, &headers) {
            Ok(response) => response,
            Err(err) => {
                let sanitized = sanitize_billing_error(err, credential.token());
                let auth_status = match sanitized {
                    BillingError::Auth(_) => AuthStatus::Unauthorized,
                    _ => AuthStatus::Ok,
                };
                health.auth_status = Some(auth_status.as_str().to_string());
                health.status = Some("degraded".to_string());
                health.record_error(observed_at, sanitized.to_string());
                return AllowancePollResult {
                    snapshots: Vec::new(),
                    health,
                    error: Some(sanitized),
                };
            }
        };

        if (200..300).contains(&response.status) {
            match parse_usage_response(&response.body, observed_at) {
                Ok(snapshots) if !snapshots.is_empty() => {
                    health.auth_status = Some(AuthStatus::Ok.as_str().to_string());
                    health.status = Some("ok".to_string());
                    health.record_ok(observed_at);
                    AllowancePollResult {
                        snapshots,
                        health,
                        error: None,
                    }
                }
                Ok(_) => {
                    let err = BillingError::Parse(
                        "usage response contained no allowance windows".to_string(),
                    );
                    self.fail_health(&mut health, observed_at, &credential, AuthStatus::Ok, err)
                }
                Err(err) => {
                    let sanitized = sanitize_billing_error(err, credential.token());
                    self.fail_health(
                        &mut health,
                        observed_at,
                        &credential,
                        AuthStatus::Ok,
                        sanitized,
                    )
                }
            }
        } else if response.status == 401 || response.status == 403 {
            let message = format!("unauthorized (http status {})", response.status);
            health.auth_status = Some(AuthStatus::Unauthorized.as_str().to_string());
            health.status = Some("degraded".to_string());
            let safe_message = scrub_secret(&message, credential.token());
            health.record_error(observed_at, safe_message);
            AllowancePollResult {
                snapshots: Vec::new(),
                health,
                error: Some(BillingError::Auth(message)),
            }
        } else {
            let err = BillingError::Status(response.status);
            self.fail_health(&mut health, observed_at, &credential, AuthStatus::Ok, err)
        }
    }

    fn fail_health(
        &self,
        health: &mut AdapterHealth,
        observed_at: &str,
        credential: &ResolvedCredential,
        auth_status: AuthStatus,
        err: BillingError,
    ) -> AllowancePollResult {
        let sanitized = sanitize_billing_error(err, credential.token());
        health.auth_status = Some(auth_status.as_str().to_string());
        health.status = Some("degraded".to_string());
        health.record_error(observed_at, sanitized.to_string());
        AllowancePollResult {
            snapshots: Vec::new(),
            health: health.clone(),
            error: Some(sanitized),
        }
    }
}

fn sanitize_billing_error(err: BillingError, token: &str) -> BillingError {
    match err {
        BillingError::Http(message) => BillingError::Http(scrub_secret(&message, token)),
        BillingError::Status(status) => BillingError::Status(status),
        BillingError::Auth(message) => BillingError::Auth(scrub_secret(&message, token)),
        BillingError::Parse(message) => BillingError::Parse(scrub_secret(&message, token)),
        BillingError::Config(message) => BillingError::Config(scrub_secret(&message, token)),
        BillingError::Unsupported(message) => {
            BillingError::Unsupported(scrub_secret(&message, token))
        }
    }
}

impl ProviderBillingAdapter for OpenCodeGoBillingAdapter {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn capabilities(&self) -> BillingCapabilities {
        BillingCapabilities {
            usage_endpoint: Some(self.usage_url.clone()),
            windows: vec![
                AllowanceWindow::Rolling5h,
                AllowanceWindow::Weekly,
                AllowanceWindow::Monthly,
            ],
            models_endpoint: Some(self.models_url.clone()),
            plan_metadata: true,
        }
    }

    fn fetch_allowance(
        &self,
        http: &dyn BillingHttp,
    ) -> Result<Vec<AllowanceSnapshot>, UsageError> {
        let observed_at = now_rfc3339_utc();
        let result = self.poll_once(http, &observed_at);
        if let Some(err) = result.error {
            Err(err.into())
        } else {
            Ok(result.snapshots)
        }
    }

    fn fetch_plan_metadata(&self, http: &dyn BillingHttp) -> Result<Vec<PlanMetadata>, UsageError> {
        let response = http.get(&self.models_url, &[])?;
        if (200..300).contains(&response.status) {
            parse_plan_metadata(&response.body, &self.provider_id).map_err(Into::into)
        } else if response.status == 401 || response.status == 403 {
            Err(
                BillingError::Auth(format!("unauthorized (http status {})", response.status))
                    .into(),
            )
        } else {
            Err(BillingError::Status(response.status).into())
        }
    }

    fn poll_interval(&self) -> Duration {
        self.poll_interval
    }
}

/// Parse a `GET /inference/go/v1/usage` response body into three validated,
/// deterministically keyed snapshots (`rolling_5h`, `weekly`, `monthly`).
pub fn parse_usage_response(
    body: &str,
    observed_at: &str,
) -> Result<Vec<AllowanceSnapshot>, BillingError> {
    if !is_valid_rfc3339_utc(observed_at) {
        return Err(BillingError::Config(format!(
            "observed_at must be RFC3339 UTC, got {observed_at:?}"
        )));
    }
    let value: Value = serde_json::from_str(body)
        .map_err(|err| BillingError::Parse(format!("invalid usage response json: {err}")))?;
    let usage = value
        .get("usage")
        .ok_or_else(|| BillingError::Parse("usage response missing usage object".to_string()))?;
    if !usage.is_object() {
        return Err(BillingError::Parse(
            "usage response usage field must be an object".to_string(),
        ));
    }
    let mut snapshots = Vec::new();
    let mut saw_window = false;
    for (key, window) in [
        ("rolling", AllowanceWindow::Rolling5h),
        ("weekly", AllowanceWindow::Weekly),
        ("monthly", AllowanceWindow::Monthly),
    ] {
        let Some(item) = usage.get(key) else {
            continue;
        };
        if item.is_null() {
            continue;
        }
        saw_window = true;
        if let Some(snapshot) = parse_window(item, window, observed_at)? {
            snapshots.push(snapshot);
        }
    }
    if !saw_window || snapshots.is_empty() {
        return Err(BillingError::Parse(
            "usage response contains no allowance windows".to_string(),
        ));
    }
    Ok(snapshots)
}

fn parse_window(
    item: &Value,
    window: AllowanceWindow,
    observed_at: &str,
) -> Result<Option<AllowanceSnapshot>, BillingError> {
    let Some(obj) = item.as_object() else {
        return Err(BillingError::Parse(format!(
            "usage window '{}' must be an object",
            window.as_str()
        )));
    };
    let Some(percent) = obj.get("percent").and_then(Value::as_f64) else {
        return Ok(None);
    };
    if !percent.is_finite() || percent < 0.0 {
        return Err(BillingError::Parse(format!(
            "usage window '{}' has invalid percent",
            window.as_str()
        )));
    }
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string);
    let resets_at = obj
        .get("resetsAt")
        .or_else(|| obj.get("resets_at"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let rate_limit_status = obj
        .get("rate_limit_status")
        .or_else(|| obj.get("rateLimitStatus"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let snapshot = AllowanceSnapshot {
        id: String::new(),
        idempotency_key: None,
        provider_id: OPENCODE_GO_PROVIDER_ID.to_string(),
        window,
        percent_consumed: percent,
        resets_at,
        status,
        rate_limit_status,
        observed_at: observed_at.to_string(),
        adapter_id: OPENCODE_GO_ADAPTER_ID.to_string(),
        raw_source_json: Some(Value::Object(obj.clone())),
    };
    let (_key, prepared) =
        prepare_allowance_snapshot(snapshot).map_err(|err| BillingError::Parse(err.to_string()))?;
    Ok(Some(prepared))
}

fn snapshot_key(snapshot: &AllowanceSnapshot) -> Option<String> {
    snapshot
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .or_else(|| (!snapshot.id.trim().is_empty()).then(|| snapshot.id.clone()))
}

/// Merge newly parsed snapshots into an existing history, dropping entries
/// whose deterministic idempotency key is already present (or duplicated
/// within the same batch). Returns only the newly inserted snapshots.
pub fn merge_allowance_snapshots(
    existing: &mut Vec<AllowanceSnapshot>,
    incoming: Vec<AllowanceSnapshot>,
) -> Vec<AllowanceSnapshot> {
    let mut seen: BTreeSet<String> = existing.iter().filter_map(snapshot_key).collect();
    let mut inserted = Vec::new();
    for snapshot in incoming {
        if let Some(key) = snapshot_key(&snapshot) {
            if !seen.insert(key) {
                continue;
            }
        }
        existing.push(snapshot.clone());
        inserted.push(snapshot);
    }
    inserted
}

/// Build a default adapter for a home directory and secret backend.
pub fn default_adapter(
    home: impl AsRef<std::path::Path>,
    backend: Arc<dyn umr_secrets::SecretStoreBackend>,
) -> OpenCodeGoBillingAdapter {
    OpenCodeGoBillingAdapter::new(CredentialResolver::new(home, backend))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::credentials::{CredentialError, CredentialSource};
    use crate::billing::BillingHttpResponse;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use umr_core::secret::{SecretRef, SecretStore};
    use umr_secrets::{InMemorySecretStore, SecretStoreBackend};

    const USAGE_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../umr-adapters/tests/fixtures/usage/opencode_go_usage.json"
    ));
    const MODELS_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../umr-adapters/tests/fixtures/usage/opencode_go_models.json"
    ));
    const TOKEN_CANARY: &str = "oc_sk_BILLING_TEST_TOKEN_CANARY_42";

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_home(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "umr-usage-billing-{}-{}-{}",
            std::process::id(),
            label,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn missing_env_ref() -> SecretRef {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        SecretRef::new(
            SecretStore::Environment,
            format!("UMR_TEST_OPENCODE_MISSING_{}_{}", std::process::id(), n),
        )
    }

    fn resolver_with_token(home: &PathBuf, token: &str) -> CredentialResolver {
        let backend = Arc::new(InMemorySecretStore::new());
        let reference = SecretRef::new(SecretStore::Keychain, "umr/opencode-go");
        backend
            .write(reference.store, &reference.key, token)
            .unwrap();
        CredentialResolver::new(home, backend)
            .with_refs(vec![reference])
            .with_console_credential_path(home.join("missing-console.json"))
            .with_now_epoch_secs(1_800_000_000)
    }

    fn resolver_missing(home: &PathBuf) -> CredentialResolver {
        let backend = Arc::new(InMemorySecretStore::new());
        CredentialResolver::new(home, backend)
            .with_refs(vec![missing_env_ref()])
            .with_console_credential_path(home.join("missing-console.json"))
            .with_now_epoch_secs(1_800_000_000)
    }

    type RecordedCalls = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

    #[derive(Clone)]
    struct FakeBillingHttp {
        response: Result<BillingHttpResponse, BillingError>,
        calls: RecordedCalls,
    }

    impl FakeBillingHttp {
        fn new(response: Result<BillingHttpResponse, BillingError>) -> Self {
            Self {
                response,
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn status(status: u16, body: &str) -> Self {
            Self::new(Ok(BillingHttpResponse {
                status,
                headers: Vec::new(),
                body: body.to_string(),
            }))
        }

        fn ok(body: &str) -> Self {
            Self::status(200, body)
        }

        fn failure(err: BillingError) -> Self {
            Self::new(Err(err))
        }

        fn calls(&self) -> Vec<(String, Vec<(String, String)>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl BillingHttp for FakeBillingHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
        ) -> Result<BillingHttpResponse, BillingError> {
            self.calls
                .lock()
                .unwrap()
                .push((url.to_string(), headers.to_vec()));
            self.response.clone()
        }
    }

    fn assert_no_canary(text: &str) {
        assert!(!text.contains(TOKEN_CANARY), "leaked canary: {text}");
    }

    #[test]
    fn t_go_01_parses_fixture_into_three_windows_and_sends_auth_header() {
        let home = temp_home("go01");
        let adapter = OpenCodeGoBillingAdapter::new(resolver_with_token(&home, TOKEN_CANARY));
        let http = FakeBillingHttp::ok(USAGE_FIXTURE);
        let result = adapter.poll_once(&http, "2026-12-20T10:00:00Z");
        assert!(result.error.is_none());
        assert_eq!(result.snapshots.len(), 3);
        let windows: Vec<AllowanceWindow> = result.snapshots.iter().map(|s| s.window).collect();
        assert_eq!(
            windows,
            vec![
                AllowanceWindow::Rolling5h,
                AllowanceWindow::Weekly,
                AllowanceWindow::Monthly
            ]
        );
        assert_eq!(result.snapshots[0].percent_consumed, 16.0);
        assert_eq!(result.snapshots[1].percent_consumed, 6.0);
        assert_eq!(result.snapshots[2].percent_consumed, 3.0);
        for snapshot in &result.snapshots {
            assert_eq!(snapshot.provider_id, "opencode-go");
            assert_eq!(snapshot.adapter_id, "opencode-go");
            assert_eq!(snapshot.status.as_deref(), Some("ok"));
            assert_eq!(snapshot.observed_at, "2026-12-20T10:00:00Z");
            assert!(snapshot.raw_source_json.is_some());
            assert!(snapshot.validate().is_ok());
        }
        assert_eq!(
            result.snapshots[0].resets_at.as_deref(),
            Some("2026-12-20T13:47:38.000Z")
        );
        assert_eq!(
            result.snapshots[1].resets_at.as_deref(),
            Some("2026-12-21T00:00:00.000Z")
        );
        assert_eq!(
            result.snapshots[2].resets_at.as_deref(),
            Some("2027-01-20T08:45:15.000Z")
        );
        assert_eq!(
            result.snapshots[0].idempotency_key.as_deref(),
            Some("go_usage:rolling_5h:2026-12-20T13:47:38.000Z:2026-12-20T10:00:00Z")
        );

        assert_eq!(result.health.auth_status.as_deref(), Some("ok"));
        assert_eq!(result.health.status.as_deref(), Some("ok"));
        assert_eq!(result.health.ok_count, 1);
        assert_eq!(result.health.error_count, 0);
        assert!(result.health.last_error.is_none());

        let calls = http.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, OPENCODE_GO_USAGE_URL);
        assert_eq!(calls[0].1[0].0, "Authorization");
        assert!(calls[0].1[0].1.starts_with("Bearer "));
        // Token is only in the in-memory request header, never in health/snapshots.
        assert_no_canary(&serde_json::to_string(&result.health).unwrap());
        assert_no_canary(&serde_json::to_string(&result.snapshots).unwrap());

        let capabilities = adapter.capabilities();
        assert_eq!(
            capabilities.usage_endpoint.as_deref(),
            Some(OPENCODE_GO_USAGE_URL)
        );
        assert_eq!(
            capabilities.models_endpoint.as_deref(),
            Some(OPENCODE_GO_MODELS_URL)
        );
        assert!(capabilities.plan_metadata);
        assert_eq!(capabilities.windows.len(), 3);
        assert_eq!(adapter.provider_id(), "opencode-go");
        assert_eq!(adapter.poll_interval(), Duration::from_secs(300));

        // Trait fetch_allowance works against the same mock (uses now()).
        let adapter_trait: &dyn ProviderBillingAdapter = &adapter;
        let snaps = adapter_trait
            .fetch_allowance(&FakeBillingHttp::ok(USAGE_FIXTURE))
            .expect("fetch allowance");
        assert_eq!(snaps.len(), 3);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn t_go_02_repeated_polls_same_bucket_dedupe_history_grows_only_on_new_key() {
        let home = temp_home("go02");
        let adapter = OpenCodeGoBillingAdapter::new(resolver_with_token(&home, TOKEN_CANARY));
        let http = FakeBillingHttp::ok(USAGE_FIXTURE);
        let first = adapter.poll_once(&http, "2026-12-20T10:00:12Z");
        let second = adapter.poll_once(&http, "2026-12-20T10:00:45Z");
        let third = adapter.poll_once(&http, "2026-12-20T10:01:00Z");
        let mut history = Vec::new();
        let inserted_first = merge_allowance_snapshots(&mut history, first.snapshots);
        assert_eq!(inserted_first.len(), 3);
        let inserted_second = merge_allowance_snapshots(&mut history, second.snapshots);
        assert_eq!(inserted_second.len(), 0);
        assert_eq!(history.len(), 3);
        let inserted_third = merge_allowance_snapshots(&mut history, third.snapshots);
        assert_eq!(inserted_third.len(), 3);
        assert_eq!(history.len(), 6);
        // Keys are deterministic across repeated parses in the same bucket.
        let a = parse_usage_response(USAGE_FIXTURE, "2026-12-20T10:00:00Z").unwrap();
        let b = parse_usage_response(USAGE_FIXTURE, "2026-12-20T10:00:59Z").unwrap();
        for (left, right) in a.iter().zip(b.iter()) {
            assert_eq!(left.idempotency_key, right.idempotency_key);
            assert_eq!(left.id, right.id);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn t_go_03_auth_failures_map_to_health_without_snapshots_or_secrets() {
        // 401 -> unauthorized.
        let home = temp_home("go03-401");
        let adapter = OpenCodeGoBillingAdapter::new(resolver_with_token(&home, TOKEN_CANARY));
        let http = FakeBillingHttp::status(401, "unauthorized");
        let result = adapter.poll_once(&http, "2026-12-20T10:00:00Z");
        assert!(result.snapshots.is_empty());
        assert_eq!(result.health.auth_status.as_deref(), Some("unauthorized"));
        assert_eq!(result.health.error_count, 1);
        assert_eq!(
            result
                .error
                .as_ref()
                .map(|e| matches!(e, BillingError::Auth(_))),
            Some(true)
        );
        assert_no_canary(&serde_json::to_string(&result.health).unwrap());
        assert_no_canary(&format!("{:?}", result.error));
        let trait_result = adapter.fetch_allowance(&FakeBillingHttp::status(403, "forbidden"));
        assert!(matches!(trait_result, Err(UsageError::Auth(_))));
        let _ = std::fs::remove_dir_all(&home);

        // Expired console credential -> expired, no HTTP call.
        let home = temp_home("go03-expired");
        let credential_path = home.join("credential.json");
        std::fs::write(
            &credential_path,
            r#"{"access":"oc_oauth_EXPIRED_TOKEN","refresh":"R","expires":1000,"email":"x@y.invalid"}"#,
        )
        .unwrap();
        let resolver = CredentialResolver::new(&home, Arc::new(InMemorySecretStore::new()))
            .with_refs(vec![missing_env_ref()])
            .with_console_credential_path(&credential_path)
            .with_now_epoch_secs(2000);
        let adapter = OpenCodeGoBillingAdapter::new(resolver);
        let http = FakeBillingHttp::ok(USAGE_FIXTURE);
        let result = adapter.poll_once(&http, "2026-12-20T10:00:00Z");
        assert!(result.snapshots.is_empty());
        assert_eq!(result.health.auth_status.as_deref(), Some("expired"));
        assert_eq!(result.health.ok_count, 0);
        assert!(http.calls().is_empty());
        assert!(!format!("{:?}", result.health).contains("oc_oauth_EXPIRED_TOKEN"));
        assert!(!format!("{:?}", result.error).contains("oc_oauth_EXPIRED_TOKEN"));
        let _ = std::fs::remove_dir_all(&home);

        // Missing credential -> missing, no panic.
        let home = temp_home("go03-missing");
        let adapter = OpenCodeGoBillingAdapter::new(resolver_missing(&home));
        let http = FakeBillingHttp::ok(USAGE_FIXTURE);
        let result = adapter.poll_once(&http, "2026-12-20T10:00:00Z");
        assert!(result.snapshots.is_empty());
        assert_eq!(result.health.auth_status.as_deref(), Some("missing"));
        assert!(http.calls().is_empty());
        assert!(matches!(result.error, Some(BillingError::Auth(_))));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn network_failure_and_malformed_body_are_reported_without_secrets() {
        let home = temp_home("go03-network");
        let adapter = OpenCodeGoBillingAdapter::new(resolver_with_token(&home, TOKEN_CANARY));
        // Transport failure whose raw message embeds the token must be scrubbed.
        let http = FakeBillingHttp::failure(BillingError::Http(format!(
            "connect failed with header Bearer {TOKEN_CANARY}"
        )));
        let result = adapter.poll_once(&http, "2026-12-20T10:00:00Z");
        assert!(result.snapshots.is_empty());
        assert_eq!(result.health.auth_status.as_deref(), Some("ok"));
        assert_eq!(result.health.error_count, 1);
        let health_text = serde_json::to_string(&result.health).unwrap();
        assert_no_canary(&health_text);
        assert!(health_text.contains("redacted"));
        assert!(matches!(result.error, Some(BillingError::Http(_))));
        let err_text = result.error.unwrap().to_string();
        assert_no_canary(&err_text);

        for body in [
            "not json",
            "{}",
            r#"{"usage":{}}"#,
            r#"{"usage":{"rolling":"bad"}}"#,
        ] {
            let result = adapter.poll_once(&FakeBillingHttp::ok(body), "2026-12-20T10:00:00Z");
            assert!(result.snapshots.is_empty(), "body {body}");
            assert_eq!(result.health.auth_status.as_deref(), Some("ok"));
            assert_eq!(result.health.error_count, 1);
            assert!(matches!(result.error, Some(BillingError::Parse(_))));
        }

        // 500 -> status error, auth still ok.
        let result = adapter.poll_once(
            &FakeBillingHttp::status(500, "oops"),
            "2026-12-20T10:00:00Z",
        );
        assert!(result.snapshots.is_empty());
        assert_eq!(result.health.auth_status.as_deref(), Some("ok"));
        assert!(matches!(result.error, Some(BillingError::Status(500))));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn t_go_04_adapter_fetches_plan_metadata_from_models_fixture() {
        let home = temp_home("go04");
        let adapter = OpenCodeGoBillingAdapter::new(resolver_missing(&home));
        let http = FakeBillingHttp::ok(MODELS_FIXTURE);
        let plans = adapter.fetch_plan_metadata(&http).expect("plan metadata");
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].provider_id, "opencode-go");
        assert_eq!(plans[0].model_id, "example-model-alpha");
        assert_eq!(plans[0].limit_context, Some(1_000_000));
        assert_eq!(plans[0].limit_output, Some(384_000));
        assert_eq!(
            plans[0].cost.as_ref().unwrap()["text"]["input"]["price"],
            0.15
        );
        assert_eq!(
            plans[0].cost.as_ref().unwrap()["multipliers"][0]["factor"],
            2.0
        );
        let calls = http.calls();
        assert_eq!(calls[0].0, OPENCODE_GO_MODELS_URL);
        assert!(calls[0].1.is_empty(), "models endpoint is unauthenticated");

        // Parse/malformed and auth/status failures surface as UsageError.
        assert!(matches!(
            adapter.fetch_plan_metadata(&FakeBillingHttp::ok("not json")),
            Err(UsageError::Parse(_))
        ));
        assert!(matches!(
            adapter.fetch_plan_metadata(&FakeBillingHttp::status(401, "")),
            Err(UsageError::Auth(_))
        ));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn credential_resolver_console_fallback_works_through_adapter() {
        let home = temp_home("console-adapter");
        let credential_path = home.join("credential.json");
        std::fs::write(
            &credential_path,
            r#"{"access":"oc_oauth_ADAPTER_CANARY","refresh":"REFRESH_CANARY","expires":1900000000,"email":"a@b.invalid"}"#,
        )
        .unwrap();
        let resolver = CredentialResolver::new(&home, Arc::new(InMemorySecretStore::new()))
            .with_refs(vec![missing_env_ref()])
            .with_console_credential_path(&credential_path)
            .with_now_epoch_secs(1_800_000_000);
        let adapter = OpenCodeGoBillingAdapter::new(resolver);
        let http = FakeBillingHttp::ok(USAGE_FIXTURE);
        let result = adapter.poll_once(&http, "2026-12-20T10:00:00Z");
        assert!(result.error.is_none());
        assert_eq!(http.calls()[0].1[0].1, "Bearer oc_oauth_ADAPTER_CANARY");
        let dump = format!(
            "{:?}{:?}{}",
            result.health,
            result.snapshots,
            serde_json::to_string(&result.snapshots).unwrap()
        );
        assert!(!dump.contains("oc_oauth_ADAPTER_CANARY"));
        assert!(!dump.contains("REFRESH_CANARY"));
        assert!(!dump.contains("a@b.invalid"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn credential_helpers_and_sources_expose_expected_metadata() {
        let home = temp_home("helpers");
        let resolver = resolver_missing(&home);
        let refs = resolver.refs();
        assert_eq!(refs.len(), 1);
        let err = CredentialError::Missing;
        assert_eq!(err.auth_status(), AuthStatus::Missing);

        let credential_path = home.join("credential.json");
        std::fs::write(
            &credential_path,
            r#"{"access":"oc_oauth_HELPER_TOKEN","expires":1900000000}"#,
        )
        .unwrap();
        let cred = crate::billing::credentials::resolve_console_credential_file(
            &credential_path,
            1_800_000_000,
        )
        .expect("credential");
        assert_eq!(cred.source(), &CredentialSource::ConsoleOAuth);
        assert_eq!(cred.expires_epoch(), Some(1_900_000_000));
        assert_eq!(cred.token(), "oc_oauth_HELPER_TOKEN");
        let _ = std::fs::remove_dir_all(&home);
    }
}
