//! End-to-end sync integration tests (Milestone 5, increment 5a).
//!
//! These tests exercise the *whole* sync path as a black box against real files
//! on disk — read → backup → plan → apply → atomic write → (optional) rollback —
//! for **both** the OpenCode and Pi adapters. The pure planning/apply/backup logic
//! is unit-tested inside `opencode_sync.rs` / `pi_sync.rs`; here we prove the pieces
//! fit together.
//!
//! Each test owns a unique temp directory under `std::env::temp_dir()` (named with
//! the process id plus a per-process counter and a nanosecond timestamp, so parallel
//! tests never clobber one another), writes its inputs, runs the function, asserts,
//! and cleans up. Only the standard library is used (`std::fs`, `std::path`, …).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use umr_adapters::{
    read_opencode_config, read_pi_config, rollback_opencode, rollback_pi, sync_opencode, sync_pi,
    AdapterError, Ownership, SyncChangeKind,
};
use umr_core::{Authentication, ProtocolId, Provider, Registry, SecretRef, SecretStore};

/// Per-process counter giving each temp dir a unique suffix.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create a fresh, uniquely-named temp directory and return its path.
///
/// Named with the process id so repeated runs of the same test binary never
/// collide, plus a nanosecond clock and the per-process counter for extra
/// insurance against parallel test runs.
fn mk_temp_dir(prefix: &str) -> PathBuf {
    let pid = std::process::id();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is ahead of the unix epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("umr-e2e-{prefix}-{pid}-{nanos}-{n}"));
    // Start from a clean slate in case a previous run left it behind.
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Write `contents` to `dir/<name>` and return the config path.
fn write_config(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, contents).expect("write config");
    path
}

/// OpenCode registry: a single `openrouter` provider with an environment-backed
/// bearer credential (projects to an `${...}` reference).
fn opencode_registry() -> Registry {
    let mut registry = Registry::new();
    registry.providers.insert(
        "openrouter".into(),
        Provider::hosted(
            "OpenRouter",
            ProtocolId::openai_chat(),
            "https://openrouter.ai/api/v1",
            Authentication::Bearer {
                secret_ref: SecretRef::new(SecretStore::Environment, "OPENROUTER_API_KEY"),
            },
        ),
    );
    registry
}

/// OpenCode registry whose `openrouter` provider is keychain-backed
/// (`NeedsResolution` — a credential the sync cannot render).
fn keychain_opencode_registry() -> Registry {
    let mut registry = Registry::new();
    registry.providers.insert(
        "openrouter".into(),
        Provider::hosted(
            "OpenRouter",
            ProtocolId::openai_chat(),
            "https://openrouter.ai/api/v1",
            Authentication::Bearer {
                secret_ref: SecretRef::keychain("opencode"),
            },
        ),
    );
    registry
}

/// Pi registry: a single `anthropic` provider with an environment-backed bearer
/// credential.
fn pi_registry() -> Registry {
    let mut registry = Registry::new();
    registry.providers.insert(
        "anthropic".into(),
        Provider::hosted(
            "Anthropic",
            ProtocolId::anthropic_messages(),
            "https://api.anthropic.com",
            Authentication::Bearer {
                secret_ref: SecretRef::new(SecretStore::Environment, "ANTHROPIC_API_KEY"),
            },
        ),
    );
    registry
}

// ---------------------------------------------------------------------------
// OpenCode end-to-end
// ---------------------------------------------------------------------------

/// Adding a missing provider: an empty config gains the provider, `applied` is
/// true, and a backup file is written to disk.
#[test]
fn sync_opencode_adds_missing_provider() {
    let dir = mk_temp_dir("opencode-add");
    let cfg = write_config(&dir, "opencode.jsonc", r#"{"providers":[]}"#);
    let registry = opencode_registry();

    let result = sync_opencode(&cfg, &registry, Ownership::UmrManaged).expect("sync");

    assert!(result.applied, "the write should land");
    assert_eq!(result.changes.len(), 1, "exactly one change is planned");
    assert_eq!(result.changes[0].kind, SyncChangeKind::Create);
    assert_eq!(result.backups.len(), 1, "a backup is created");

    // The provider now exists in the file, carrying at least its id.
    let config = read_opencode_config(&cfg).expect("read after sync");
    assert_eq!(config.providers.len(), 1);
    assert_eq!(config.providers[0].id, "openrouter");

    // The backup carries the deterministic `<basename>-1` id and the backup file
    // physically exists on disk (inside `.umr-backups/`).
    let backup = &result.backups[0];
    assert!(
        backup.id.ends_with("opencode-1"),
        "backup id is <basename>-1: {}",
        backup.id
    );
    assert!(
        backup
            .path
            .contains(&format!("{}-1", cfg.file_stem().unwrap().to_string_lossy())),
        "backup file lives under .umr-backups: {}",
        backup.path
    );
    assert!(
        fs::metadata(&backup.path).is_ok(),
        "backup file exists on disk: {}",
        backup.path
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Running sync twice never duplicates a provider: the second run only updates
/// the existing one (never `Create`), and the file still holds a single provider.
#[test]
fn sync_opencode_is_idempotent() {
    let dir = mk_temp_dir("opencode-idempotent");
    let cfg = write_config(&dir, "opencode.jsonc", r#"{"providers":[]}"#);
    let registry = opencode_registry();

    let first = sync_opencode(&cfg, &registry, Ownership::UmrManaged).expect("sync 1");
    let after_first = read_opencode_config(&cfg).expect("read after 1");
    assert_eq!(after_first.providers.len(), 1);
    assert!(
        first
            .changes
            .iter()
            .any(|c| c.kind == SyncChangeKind::Create),
        "the first run should Create the missing provider"
    );

    // A second backup was taken as well (the write path always backs up first).
    assert_eq!(first.backups.len(), 1);

    let second = sync_opencode(&cfg, &registry, Ownership::UmrManaged).expect("sync 2");

    // No duplicate provider appears.
    let after_second = read_opencode_config(&cfg).expect("read after 2");
    assert_eq!(
        after_second.providers.len(),
        1,
        "a second run must not add a duplicate provider"
    );

    // The second run only updates the existing provider — never Creates again.
    assert!(
        !second
            .changes
            .iter()
            .any(|c| c.kind == SyncChangeKind::Create),
        "the second run must not Create a provider"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// `rollback_opencode` restores the exact pre-sync content.
#[test]
fn sync_opencode_rollback_reverts() {
    let dir = mk_temp_dir("opencode-rollback");
    let original = r#"{"providers":[{"id":"legacy","api_key":"old"}]}"#;
    let cfg = write_config(&dir, "opencode.jsonc", original);
    let registry = opencode_registry();

    let result = sync_opencode(&cfg, &registry, Ownership::UmrManaged).expect("sync");

    // After sync the legacy provider coexists with the synced one.
    let after = read_opencode_config(&cfg).expect("read after sync");
    assert!(after.providers.len() >= 2, "sync added a provider");

    // Roll back using the very backup sync took before writing.
    rollback_opencode(&cfg, &result.backups[0]).expect("rollback");

    let restored = read_opencode_config(&cfg).expect("read after rollback");
    assert_eq!(
        restored.providers.len(),
        1,
        "rollback reverts to the single original provider"
    );
    assert_eq!(restored.providers[0].id, "legacy");
    assert_eq!(restored.providers[0].api_key.as_deref(), Some("old"));

    let _ = fs::remove_dir_all(&dir);
}

/// A provider whose registry credential is `NeedsResolution` (keychain-backed) is
/// preserved and never overwritten with a fabricated credential placeholder.
#[test]
fn sync_opencode_never_clobbers_needs_resolution() {
    let dir = mk_temp_dir("opencode-needs-resolution");
    // Provider already present with a matching base URL but no credential of its own.
    let cfg = write_config(
        &dir,
        "opencode.jsonc",
        r#"{"providers":[{"id":"openrouter","api_base":"https://openrouter.ai/api/v1"}]}"#,
    );
    let registry = keychain_opencode_registry();

    let _ = sync_opencode(&cfg, &registry, Ownership::UmrManaged).expect("sync");

    let config = read_opencode_config(&cfg).expect("read after sync");
    assert_eq!(
        config.providers.len(),
        1,
        "the provider is preserved, not dropped"
    );

    // The sync must not fabricate a credential for a NeedsResolution provider:
    // no literal key was written, and no "<needs-resolution>" placeholder text
    // leaked into the file.
    let raw = fs::read_to_string(&cfg).expect("read raw file");
    assert!(
        config.providers[0].api_key.is_none(),
        "a NeedsResolution credential must not be written as a literal"
    );
    assert!(
        !raw.contains("needs-resolution"),
        "no needs-resolution placeholder was written"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Syncing against a non-existent config is a hard IO error — never a panic and
/// never a silently-created file.
#[test]
fn sync_opencode_missing_file_is_io_error() {
    let dir = mk_temp_dir("opencode-missing");
    let cfg = dir.join("opencode.jsonc"); // never created
    let registry = opencode_registry();

    let err = sync_opencode(&cfg, &registry, Ownership::UmrManaged).unwrap_err();
    assert!(
        matches!(err, AdapterError::Io { .. }),
        "a missing config is an IO error: {err:?}"
    );
    assert!(
        !cfg.exists(),
        "sync must not create a config file for a missing one"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Pi end-to-end
// ---------------------------------------------------------------------------

/// Adding a missing provider to an empty Pi config.
#[test]
fn sync_pi_adds_missing_provider() {
    let dir = mk_temp_dir("pi-add");
    let cfg = write_config(&dir, "settings.json", r#"{"models":[]}"#);
    let registry = pi_registry();

    let result = sync_pi(&cfg, &registry, Ownership::UmrManaged).expect("sync");

    assert!(result.applied, "the write should land");
    assert_eq!(result.changes.len(), 1, "exactly one change is planned");
    assert_eq!(result.changes[0].kind, SyncChangeKind::Create);
    assert_eq!(result.backups.len(), 1, "a backup is created");

    let config = read_pi_config(&cfg).expect("read after sync");
    assert_eq!(config.models.len(), 1);
    assert_eq!(config.models[0].id, "anthropic");

    let backup = &result.backups[0];
    assert!(
        backup.id.ends_with("settings-1"),
        "backup id is <basename>-1: {}",
        backup.id
    );
    assert!(
        backup
            .path
            .contains(&format!("{}-1", cfg.file_stem().unwrap().to_string_lossy())),
        "backup file lives under .umr-backups: {}",
        backup.path
    );
    assert!(fs::metadata(&backup.path).is_ok(), "backup file exists");

    let _ = fs::remove_dir_all(&dir);
}

/// `rollback_pi` restores the exact pre-sync content.
#[test]
fn sync_pi_rollback_reverts() {
    let dir = mk_temp_dir("pi-rollback");
    let original = r#"{"models":[{"id":"legacy/x","api_key":"old"}]}"#;
    let cfg = write_config(&dir, "settings.json", original);
    let registry = pi_registry();

    let result = sync_pi(&cfg, &registry, Ownership::UmrManaged).expect("sync");

    let after = read_pi_config(&cfg).expect("read after sync");
    assert!(after.models.len() >= 2, "sync added a model");

    rollback_pi(&cfg, &result.backups[0]).expect("rollback");

    let restored = read_pi_config(&cfg).expect("read after rollback");
    assert_eq!(
        restored.models.len(),
        1,
        "rollback reverts to the single original model"
    );
    assert_eq!(restored.models[0].id, "legacy/x");
    assert_eq!(restored.models[0].api_key.as_deref(), Some("old"));

    let _ = fs::remove_dir_all(&dir);
}

/// An unmanaged model already present in the config is preserved (not deleted)
/// when the registry provider is synced in.
#[test]
fn sync_pi_preserves_existing_unmanaged_models() {
    let dir = mk_temp_dir("pi-preserve");
    let cfg = write_config(
        &dir,
        "settings.json",
        r#"{"models":[{"id":"custom/model","api_base":"https://custom.example/v1"}]}"#,
    );
    let registry = pi_registry();

    let _ = sync_pi(&cfg, &registry, Ownership::UmrManaged).expect("sync");

    let config = read_pi_config(&cfg).expect("read after sync");

    // Both the unmanaged model and the newly-synced one survive.
    assert_eq!(
        config.models.len(),
        2,
        "the unmanaged model must be preserved alongside the synced one"
    );

    let custom = config
        .models
        .iter()
        .find(|m| m.id == "custom/model")
        .expect("the unmanaged model is still present");
    assert_eq!(
        custom.api_base.as_deref(),
        Some("https://custom.example/v1"),
        "the unmanaged model is left untouched"
    );

    assert!(
        config.models.iter().any(|m| m.id == "anthropic"),
        "the registry provider was synced in"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Syncing against a non-existent config is a hard IO error — never a panic and
/// never a silently-created file.
#[test]
fn sync_pi_missing_file_is_io_error() {
    let dir = mk_temp_dir("pi-missing");
    let cfg = dir.join("settings.json"); // never created
    let registry = pi_registry();

    let err = sync_pi(&cfg, &registry, Ownership::UmrManaged).unwrap_err();
    assert!(
        matches!(err, AdapterError::Io { .. }),
        "a missing config is an IO error: {err:?}"
    );
    assert!(
        !cfg.exists(),
        "sync must not create a config file for a missing one"
    );

    let _ = fs::remove_dir_all(&dir);
}
