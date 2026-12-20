//! The Pi sync *apply* (write) half (Milestone 5, increment 3).
//!
//! Increment 3 mirrors the increment-2 OpenCode write path
//! ([`crate::opencode_sync`]) for the **Pi** coding agent. Pi config lives at
//! `$HOME/.pi/agent/settings.json` and is parsed by [`crate::pi::parse_pi_config`].
//!
//! This module is the *write* path on top of the pure planner
//! ([`plan_pi_changes`]). It reads an on-disk config, applies the planned changes
//! atomically, takes a backup before writing, and can roll back to that backup.
//!
//! Safety contract (design `05-native-sync.md` §5):
//!
//! * **Read** — [`read_pi_config`] parses an existing file. A missing or corrupt
//!   file is a hard error; we never silently overwrite an unreadable config.
//! * **Backup before write** — [`backup_config`] copies the target file into
//!   `<config_dir>/.umr-backups/<id>/…` and returns a [`Backup`]. Backups use a
//!   monotonic counter id (`<basename>-<n>`), never `Date.now`/UUID/random, so
//!   they are deterministic and testable.
//! * **Atomic write** — [`write_pi_config`] serialises to a sibling temp file and
//!   `std::fs::rename`s it into place. On POSIX/macOS a rename over an existing
//!   file is atomic, so a crash mid-write can never leave a half-written config.
//! * **Rollback** — [`rollback_pi`] copies a backup file back to the target,
//!   recovering from a failed write.
//!
//! [`sync_pi`] wires the whole flow together and returns a [`SyncResult`].

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{AdapterError, AdapterResult};
use crate::permissions;
use crate::pi::{parse_pi_config, PiConfig, PiModel};
use crate::sync::DesiredCredential;
use crate::types::{Backup, Ownership, SyncChange, SyncChangeKind, SyncResult};
use umr_core::{Authentication, Registry, SecretStore};

/// Monotonic counter guaranteeing a unique sibling temp-file name per process,
/// even under rapid repeated writes.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter giving each test fixture directory a unique name, so
/// parallel tests never clobber one another's files (used by tests only).
#[cfg(test)]
static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A registry provider normalised for the Pi wire format.
///
/// The `key` is the registry provider id, which a Pi config model matches on via
/// its `provider` field (falling back to its full `id`).
#[derive(Debug, Clone, PartialEq)]
pub struct DesiredPiProvider {
    /// The registry provider id (the map key), matched against `PiModel.provider`
    /// (falling back to `PiModel.id`).
    pub key: String,
    /// Human-readable display name, if the provider has one.
    pub display_name: Option<String>,
    /// Base URL of the provider endpoint (includes any `/v1` prefix).
    pub base_url: String,
    /// How the credential should be rendered in the agent file.
    pub credential: DesiredCredential,
    /// Whether this is the provider's default model.
    pub default: bool,
}

/// The directory that contains `path` (used as the base for `.umr-backups`).
///
/// A relative filename with no directory resolves to the current directory.
fn config_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The directory backups are stored under, for a given config path.
fn backups_dir(path: &Path) -> PathBuf {
    config_dir(path).join(".umr-backups")
}

/// The value a Pi config model uses to match a registry provider: its `provider`
/// field, falling back to its full `id`.
fn pi_model_key(model: &PiModel) -> &str {
    model.provider.as_deref().unwrap_or(model.id.as_str())
}

/// Read and parse a Pi config file.
///
/// A missing file is reported as [`AdapterError::Io`] (the caller decides
/// whether that means "not installed"); a corrupt file is a hard parse error.
/// This never mutates anything.
pub fn read_pi_config(path: &Path) -> AdapterResult<PiConfig> {
    let bytes =
        fs::read(path).map_err(|e| AdapterError::io(path.to_string_lossy().into_owned(), e))?;
    let content = String::from_utf8_lossy(&bytes);
    parse_pi_config(&content)
}

/// Registry → Pi desired-provider projection. Pure, deterministic.
///
/// Iterates `registry.providers` (a `BTreeMap`) in stable key order, so the
/// returned vector is order-stable. Each desired provider is keyed on the
/// registry provider id, which a Pi config model matches on via its `provider`
/// field (falling back to `id`).
pub fn registry_to_desired_pi_providers(registry: &Registry) -> Vec<DesiredPiProvider> {
    registry
        .providers
        .iter()
        .map(|(id, provider)| DesiredPiProvider {
            key: id.clone(),
            display_name: Some(provider.name.clone()),
            base_url: provider.base_url.clone(),
            credential: desired_credential(&provider.authentication),
            // The registry has no per-provider "default" concept for this
            // increment; a provider is not the default by default.
            default: false,
        })
        .collect()
}

/// Registry `Authentication` → [`DesiredCredential`]. Pure.
///
/// Never produces `DesiredCredential::Literal` from the registry: the registry
/// stores *references*, not values.
fn desired_credential(auth: &Authentication) -> DesiredCredential {
    match auth {
        Authentication::None => DesiredCredential::None,
        Authentication::Bearer { secret_ref } | Authentication::Basic { secret_ref } => {
            match secret_ref.store {
                SecretStore::Environment => DesiredCredential::EnvRef(secret_ref.key.clone()),
                SecretStore::Keychain => {
                    DesiredCredential::NeedsResolution(format!("keychain:{}", secret_ref.key))
                }
                SecretStore::ExternalHelper => {
                    DesiredCredential::NeedsResolution(secret_ref.key.clone())
                }
            }
        }
        Authentication::Other(_) => DesiredCredential::NeedsResolution("other".to_string()),
    }
}

/// The Pi diff. Pure. Returns only `Create`/`Update` for increment 3 (no deletes).
///
/// A config model matches a desired provider on `PiModel.provider` (falling back
/// to `PiModel.id`). On an `Update`, the change `target` is the matched model's
/// **full** `id` (`provider/model_id`), which is what the write path matches on.
pub fn plan_pi_changes(
    desired: &[DesiredPiProvider],
    config: &PiConfig,
    ownership: Ownership,
) -> Vec<SyncChange> {
    let mut changes = Vec::with_capacity(desired.len());

    for d in desired {
        match config.models.iter().find(|m| pi_model_key(m) == d.key) {
            // Missing in the config: the provider/model must be created. There is
            // no existing full id to carry, so the change targets the desired key.
            None => {
                changes.push(SyncChange {
                    kind: SyncChangeKind::Create,
                    target: d.key.clone(),
                    description: format!("create provider/model '{}'", d.key),
                    ownership,
                });
            }
            // Present: compare the resolved wire fields and emit an Update on any
            // mismatch (deriving the field list from *which* differ keeps
            // descriptions stable across runs). The change targets the model's
            // full `id`.
            Some(current) => {
                let mut fields: Vec<&str> = Vec::new();
                if current.display_name.as_deref() != d.display_name.as_deref() {
                    fields.push("display_name");
                }
                if current.api_base.as_deref() != Some(d.base_url.as_str()) {
                    fields.push("api_base");
                }
                if config_api_key_wire(&current.api_key) != credential_wire(&d.credential) {
                    fields.push("credential");
                }
                if current.default != d.default {
                    fields.push("default");
                }

                if !fields.is_empty() {
                    changes.push(SyncChange {
                        kind: SyncChangeKind::Update,
                        target: current.id.clone(),
                        description: format!(
                            "update provider/model '{}': {}",
                            current.id,
                            fields.join(", ")
                        ),
                        ownership,
                    });
                }
            }
        }
    }

    changes
}

/// Convenience: project the registry and diff in one call.
pub fn plan_pi_changes_from_registry(
    registry: &Registry,
    config: &PiConfig,
    ownership: Ownership,
) -> Vec<SyncChange> {
    plan_pi_changes(
        &registry_to_desired_pi_providers(registry),
        config,
        ownership,
    )
}

/// Apply planned changes to an in-memory [`PiConfig`].
///
/// `desired` is the registry projection (see
/// [`crate::sync::registry_to_desired_pi_providers`]) and is required so that
/// `Update` changes know the *new* field values to write — a [`SyncChange`] only
/// records *which* fields differ, never their target values.
///
/// * `Create` — append a new [`PiModel`] carrying only its target id and empty
///   optionals (per the increment-3 contract).
/// * `Update` — set only the fields that actually differ against `desired`,
///   leaving the untouched fields exactly as they were. A credential that the
///   registry cannot render (`NeedsResolution`) is left untouched rather than
///   clobbered.
///
/// Returns the list of provider/model ids that were actually applied, in change
/// order (deduplicated, in first-seen order).
pub fn apply_pi_changes(
    config: &mut PiConfig,
    changes: &[SyncChange],
    desired: &[DesiredPiProvider],
) -> Vec<String> {
    let mut applied: Vec<String> = Vec::new();

    for change in changes {
        match change.kind {
            // Missing in the config: append a model carrying only its id.
            SyncChangeKind::Create => {
                let model = PiModel {
                    id: change.target.clone(),
                    ..Default::default()
                };
                config.models.push(model);
                push_unique(&mut applied, &change.target);
            }
            // Present but drifted: set only the fields that actually differ.
            SyncChangeKind::Update => {
                // Match the config model on its full `id` (the change target).
                if let Some(existing) = config.models.iter_mut().find(|m| m.id == change.target) {
                    // Find the desired provider that this model projects to (by
                    // its `provider`/`id` key) and apply the differing fields.
                    if let Some(d) = desired.iter().find(|d| d.key == pi_model_key(existing)) {
                        apply_update_to_pi(existing, d);
                    }
                    push_unique(&mut applied, &change.target);
                }
                // No matching model in the config: nothing to update, so this
                // change is a no-op for the write path.
            }
            // Deletes are never emitted by the increment-3 planner; ignore them
            // defensively so the write path stays Create/Update only.
            SyncChangeKind::Delete => {}
        }
    }

    applied
}

/// Set the differing fields of a single Pi model from a [`DesiredPiProvider`],
/// leaving every other field untouched.
fn apply_update_to_pi(model: &mut PiModel, desired: &DesiredPiProvider) {
    if model.display_name != desired.display_name {
        model.display_name = desired.display_name.clone();
    }
    // The model's `provider` field, when present, is matched on the desired key;
    // keep it in sync when it drifts.
    if model.provider.as_deref() != Some(desired.key.as_str()) {
        model.provider = Some(desired.key.clone());
    }
    if model.api_base.as_deref() != Some(desired.base_url.as_str()) {
        model.api_base = Some(desired.base_url.clone());
    }
    // The credential is only writable when the registry can render it. A
    // `NeedsResolution` credential is left exactly as-is (never clobbered).
    if !matches!(desired.credential, DesiredCredential::NeedsResolution(_))
        && model.api_key != credential_to_api_key(&desired.credential)
    {
        model.api_key = credential_to_api_key(&desired.credential);
    }
    if model.default != desired.default {
        model.default = desired.default;
    }
}

/// The `api_key` value to write for a [`DesiredCredential`].
///
/// * `None` → no key (absent).
/// * `Literal(v)` → the literal value.
/// * `EnvRef(v)` → `${v}`.
/// * `NeedsResolution(_)` → `None`, signalling "leave the current value alone".
fn credential_to_api_key(credential: &DesiredCredential) -> Option<String> {
    match credential {
        DesiredCredential::None => None,
        DesiredCredential::Literal(v) => Some(v.clone()),
        DesiredCredential::EnvRef(v) => Some(format!("${{{}}}", v)),
        DesiredCredential::NeedsResolution(_) => None,
    }
}

/// Serialise `config` to a sibling temp file and atomically rename it onto
/// `path`.
///
/// The parent directory is created if missing. Serialization uses `serde_json`
/// (pretty); the increment-3 parser already strips comments on read, so comments
/// are not round-tripped, which the design explicitly accepts for this increment.
/// Returns an error only if the file cannot be written or renamed, in which case
/// the original `path` is left untouched.
pub fn write_pi_config(path: &Path, config: &PiConfig) -> AdapterResult<()> {
    if let Some(msg) = permissions::symlink_error(path) {
        return Err(AdapterError::SyncFailed(msg));
    }
    let dir = config_dir(path);
    fs::create_dir_all(&dir)
        .map_err(|e| AdapterError::io(dir.to_string_lossy().into_owned(), e))?;

    let json = serde_json::to_string_pretty(config)
        .map_err(|e| AdapterError::SyncFailed(format!("failed to serialise config: {e}")))?;

    // Unique sibling temp file: `<stem>.<pid>.<counter>.tmp`.
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings".to_string());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{stem}.{}.{}.tmp", std::process::id(), counter));

    // Create the temp file owner-only (spec §13), then preserve an existing
    // target's mode so a restrictive config is never widened by the rename.
    permissions::write_owner_only(&tmp, json.as_bytes())
        .map(|_| ())
        .map_err(|e| AdapterError::io(tmp.to_string_lossy().into_owned(), e))?;
    if path.exists() {
        permissions::copy_mode(path, &tmp);
    }

    // Atomic on POSIX/macOS: the rename either fully replaces `path` or fails.
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        AdapterError::io(path.to_string_lossy().into_owned(), e)
    })
}

/// Compute the next backup id for `path`: `<basename>-<n>`, where `n` is one
/// greater than the largest numeric suffix already present in the backups
/// directory. Deterministic — no timestamps, UUIDs, or randomness.
fn next_backup_id(path: &Path, backups: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings".to_string());

    let mut max_n: u64 = 0;
    if let Ok(entries) = fs::read_dir(backups) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = match name.to_str() {
                Some(n) => n,
                None => continue,
            };
            // Match exactly `<stem>-<digits>`.
            if let Some(rest) = name.strip_prefix(&format!("{stem}-")) {
                if let Ok(n) = rest.parse::<u64>() {
                    if n > max_n {
                        max_n = n;
                    }
                }
            }
        }
    }

    format!("{stem}-{}", max_n + 1)
}

/// List existing backups for `path`, newest first (descending numeric id).
///
/// A backup lives at `<config_dir>/.umr-backups/<id>/` with the config file
/// inside. Only directories whose name matches `<stem>-<digits>` (the ids
/// [`backup_config`] produces) are reported; a missing backups directory
/// yields an empty list.
pub fn list_backups(path: &Path) -> AdapterResult<Vec<Backup>> {
    let mut entries = backup_entries(path)?;
    entries.reverse();
    Ok(entries.into_iter().map(|(_, b)| b).collect())
}

/// Delete the oldest backups for `path`, keeping the `keep` newest.
///
/// Returns the removed ids, oldest first. `keep == 0` removes every backup for
/// this config. Only directories matching `<stem>-<digits>` under
/// `<config_dir>/.umr-backups` are touched; the config file itself is never
/// modified.
pub fn prune_backups(path: &Path, keep: usize) -> AdapterResult<Vec<String>> {
    let mut entries = backup_entries(path)?;
    if entries.len() <= keep {
        return Ok(Vec::new());
    }
    let remove_count = entries.len() - keep;
    let mut removed = Vec::with_capacity(remove_count);
    for (_, backup) in entries.drain(..remove_count) {
        let dir = PathBuf::from(&backup.path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(&backup.path));
        fs::remove_dir_all(&dir)
            .map_err(|e| AdapterError::io(dir.to_string_lossy().into_owned(), e))?;
        removed.push(backup.id);
    }
    Ok(removed)
}

/// Numeric-id-sorted backup entries (ascending) for `path`.
fn backup_entries(path: &Path) -> AdapterResult<Vec<(u64, Backup)>> {
    let backups = backups_dir(path);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings".to_string());
    let prefix = format!("{stem}-");
    let entries = match fs::read_dir(&backups) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(AdapterError::io(backups.to_string_lossy().into_owned(), e)),
    };
    let mut found: Vec<(u64, Backup)> = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(n) = rest.parse::<u64>() else { continue };
        let dir = entry.path();
        // The backup directory holds the copied config file; find the regular file.
        let file = fs::read_dir(&dir).ok().and_then(|rd| {
            rd.flatten()
                .find(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|e| e.path())
        });
        let Some(file) = file else { continue };
        let created_at = fs::metadata(&file)
            .and_then(|m| m.modified())
            .map(iso8601_from_system_time)
            .unwrap_or_else(|_| iso8601_now());
        found.push((
            n,
            Backup {
                id: name.to_string(),
                path: file.to_string_lossy().into_owned(),
                created_at,
            },
        ));
    }
    found.sort_by_key(|(n, _)| *n);
    Ok(found)
}

/// Back up `path` into `<config_dir>/.umr-backups/<id>/` and return a
/// [`Backup`] pointing at the copy.
///
/// The backup directory and file are created if missing. If `path` does not
/// exist, the error is returned and no backup is made.
pub fn backup_config(path: &Path) -> AdapterResult<Backup> {
    if !path.exists() {
        return Err(AdapterError::io(
            path.to_string_lossy().into_owned(),
            std::io::Error::new(std::io::ErrorKind::NotFound, "config does not exist"),
        ));
    }

    let backups = backups_dir(path);
    fs::create_dir_all(&backups)
        .map_err(|e| AdapterError::io(backups.to_string_lossy().into_owned(), e))?;
    permissions::restrict_dir_to_owner(&backups);

    let id = next_backup_id(path, &backups);
    let target = backups.join(&id);
    fs::create_dir_all(&target)
        .map_err(|e| AdapterError::io(target.to_string_lossy().into_owned(), e))?;
    permissions::restrict_dir_to_owner(&target);

    // Preserve the original file name inside the backup directory.
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_string());
    let backup_file = target.join(file_name);

    fs::copy(path, &backup_file).map(|_| ()).map_err(|e| {
        let _ = fs::remove_dir_all(&target);
        AdapterError::io(backup_file.to_string_lossy().into_owned(), e)
    })?;
    permissions::restrict_file_to_owner(&backup_file);

    Ok(Backup {
        id,
        path: backup_file.to_string_lossy().into_owned(),
        created_at: iso8601_now(),
    })
}

/// Restore `backup.path` back onto `path` (copy).
pub fn rollback_pi(path: &Path, backup: &Backup) -> AdapterResult<()> {
    if let Some(msg) = permissions::symlink_error(path) {
        return Err(AdapterError::RollbackFailed(msg));
    }
    if backup.path.is_empty() {
        return Err(AdapterError::RollbackFailed(
            "backup has no stored path".to_string(),
        ));
    }
    let target_dir = config_dir(path);
    fs::create_dir_all(&target_dir)
        .map_err(|e| AdapterError::io(target_dir.to_string_lossy().into_owned(), e))?;

    fs::copy(&backup.path, path).map(|_| ()).map_err(|e| {
        AdapterError::RollbackFailed(format!(
            "failed to copy '{}' to '{}': {}",
            backup.path,
            path.to_string_lossy(),
            e
        ))
    })
}

/// Read → (optional) backup → plan → apply → atomic write.
///
/// The current flow always takes a backup (matching the registry default of
/// `backup_before_sync == true`). It reads the config, plans the sync via
/// [`plan_pi_changes`], applies the plan, and writes atomically.
/// `SyncResult.applied` is `true` only when the write succeeded; blocked
/// changes (ownership `UserManaged`/`Unknown`) are surfaced in `warnings`.
pub fn sync_pi(
    path: &Path,
    registry: &Registry,
    ownership: Ownership,
) -> AdapterResult<SyncResult> {
    // 1. Read (hard error on missing/corrupt — never overwrite silently).
    let config = read_pi_config(path)?;

    // 2. Backup before touching anything.
    let backup = backup_config(path)?;

    // 3. Plan.
    let changes = plan_pi_changes_from_registry(registry, &config, ownership);

    // 4. Apply into a clone, then write atomically.
    let desired = registry_to_desired_pi_providers(registry);
    let mut new_config = config.clone();
    apply_pi_changes(&mut new_config, &changes, &desired);

    // Surface blocked changes (UserManaged/Unknown) as warnings; the write
    // still lands the safe subset.
    let warnings: Vec<String> = changes
        .iter()
        .filter(|c| matches!(c.ownership, Ownership::UserManaged | Ownership::Unknown))
        .map(|c| {
            format!(
                "skipped blocked change for '{}': {}",
                c.target, c.description
            )
        })
        .collect();

    // 5. Atomic write. `applied` reflects only whether this succeeded.
    let applied = write_pi_config(path, &new_config).is_ok();

    Ok(SyncResult {
        applied,
        changes,
        backups: vec![backup],
        warnings,
    })
}

/// Append `value` to `out` unless it is already present (first-seen order kept).
fn push_unique(out: &mut Vec<String>, value: &str) {
    if !out.iter().any(|s| s == value) {
        out.push(value.to_string());
    }
}

/// The credential wire string used for comparison, for a [`DesiredCredential`].
///
/// * `None` → `""`
/// * `EnvRef(v)` → `"${v}"`
/// * `NeedsResolution(_)` → `"<needs-resolution>"`
/// * `Literal(v)` → `v`
fn credential_wire(credential: &DesiredCredential) -> String {
    match credential {
        DesiredCredential::None => String::new(),
        DesiredCredential::Literal(v) => v.clone(),
        DesiredCredential::EnvRef(v) => format!("${{{}}}", v),
        DesiredCredential::NeedsResolution(_) => "<needs-resolution>".to_string(),
    }
}

/// The credential wire string for a Pi model's `api_key`.
///
/// An absent (or empty) key renders as `""`, matching `DesiredCredential::None`.
fn config_api_key_wire(api_key: &Option<String>) -> String {
    match api_key {
        Some(v) if !v.is_empty() => v.clone(),
        _ => String::new(),
    }
}

/// ISO-8601 UTC timestamp for [`Backup::created_at`], computed from the system
/// clock without adding a date dependency (Hinnant's civil-date algorithm).
fn iso8601_now() -> String {
    iso8601_from_system_time(SystemTime::now())
}

/// Format a [`SystemTime`] as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`).
fn iso8601_from_system_time(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let z = (secs / 86_400) as i64;
    let sec_of_day = secs % 86_400;
    let hh = sec_of_day / 3_600;
    let mm = (sec_of_day % 3_600) / 60;
    let ss = sec_of_day % 60;
    let (y, mo, d) = civil_from_days(z + 719_468);

    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, mo, d, hh, mm, ss)
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 → `(y, month, day)`.
fn civil_from_days(mut z: i64) -> (i64, i64, i64) {
    z += 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::parse_pi_config;
    use std::fs;
    use umr_core::{Authentication, ProtocolId, Provider, SecretRef, SecretStore};

    /// A fresh temp directory holding one config file; returns its path.
    fn temp_config_file(contents: &str) -> PathBuf {
        let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("umr-pi-sync-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("settings.json");
        fs::write(&path, contents).expect("write fixture");
        path
    }

    fn registry_with_anthropic() -> Registry {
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

    #[test]
    fn apply_create_appends_model_with_id_only() {
        let mut config = PiConfig::default();
        let changes = vec![SyncChange {
            kind: SyncChangeKind::Create,
            target: "anthropic".into(),
            description: "create provider/model 'anthropic'".into(),
            ownership: Ownership::UmrManaged,
        }];
        let applied = apply_pi_changes(&mut config, &changes, &[]);

        assert_eq!(applied, vec!["anthropic".to_string()]);
        assert_eq!(config.models.len(), 1);
        assert_eq!(config.models[0].id, "anthropic");
        assert!(config.models[0].provider.is_none());
        assert!(config.models[0].api_base.is_none());
        assert!(config.models[0].api_key.is_none());
        assert!(!config.models[0].default);
    }

    #[test]
    fn apply_update_changes_differing_fields_only() {
        // Registry provider with `Authentication::None`: only `api_base` differs,
        // so the credential field must stay untouched.
        let mut registry = Registry::new();
        registry.providers.insert(
            "anthropic".into(),
            Provider::hosted(
                "Anthropic",
                ProtocolId::anthropic_messages(),
                "https://api.anthropic.com",
                Authentication::None,
            ),
        );

        let mut config = parse_pi_config(
            r#"{"models":[{"id":"anthropic/claude-3-5-sonnet",
                "provider":"anthropic",
                "api_base":"https://old.example/v1"}]}"#,
        )
        .expect("parse");

        let desired = registry_to_desired_pi_providers(&registry);
        let changes = plan_pi_changes(&desired, &config, Ownership::UmrManaged);
        assert_eq!(changes.len(), 1);

        apply_pi_changes(&mut config, &changes, &desired);

        let m = &config.models[0];
        // api_base updated.
        assert_eq!(m.api_base.as_deref(), Some("https://api.anthropic.com"));
        // Untouched fields preserved verbatim.
        assert_eq!(m.provider.as_deref(), Some("anthropic"));
        assert_eq!(m.id, "anthropic/claude-3-5-sonnet");
        assert!(m.api_key.is_none());
    }

    #[test]
    fn apply_update_sets_env_ref_credential() {
        let mut config = parse_pi_config(
            r#"{"models":[{"id":"anthropic/claude-3-5-sonnet",
                "provider":"anthropic",
                "api_base":"https://api.anthropic.com"}]}"#,
        )
        .expect("parse");

        let registry = registry_with_anthropic();
        let desired = registry_to_desired_pi_providers(&registry);
        let changes = plan_pi_changes(&desired, &config, Ownership::UmrManaged);
        apply_pi_changes(&mut config, &changes, &desired);

        assert_eq!(
            config.models[0].api_key.as_deref(),
            Some("${ANTHROPIC_API_KEY}")
        );
    }

    #[test]
    fn apply_update_leaves_needs_resolution_credential_untouched() {
        // Registry uses a keychain credential (NeedsResolution): the existing
        // literal in the config must NOT be clobbered.
        let mut registry = Registry::new();
        registry.providers.insert(
            "anthropic".into(),
            Provider::hosted(
                "Anthropic",
                ProtocolId::anthropic_messages(),
                "https://api.anthropic.com",
                Authentication::Bearer {
                    secret_ref: SecretRef::keychain("anthropic"),
                },
            ),
        );

        let mut config = parse_pi_config(
            r#"{"models":[{"id":"anthropic/claude-3-5-sonnet",
                "provider":"anthropic",
                "api_base":"https://api.anthropic.com",
                "api_key":"sk-existing"}]}"#,
        )
        .expect("parse");

        let desired = registry_to_desired_pi_providers(&registry);
        let changes = plan_pi_changes(&desired, &config, Ownership::UmrManaged);
        assert_eq!(changes.len(), 1);

        apply_pi_changes(&mut config, &changes, &desired);

        // The pre-existing literal credential is preserved.
        assert_eq!(config.models[0].api_key.as_deref(), Some("sk-existing"));
    }

    #[test]
    fn read_write_roundtrip_preserves_models() {
        let path = temp_config_file(
            r#"{"models":[{"id":"a/x","api_key":"k1"},{"id":"b/y","api_base":"https://b"}]}"#,
        );

        let config = read_pi_config(&path).expect("read");
        assert_eq!(config.models.len(), 2);

        write_pi_config(&path, &config).expect("write");

        let back = read_pi_config(&path).expect("read back");
        assert_eq!(back.models.len(), 2);
        assert_eq!(back.models[0].id, "a/x");
        assert_eq!(back.models[0].api_key.as_deref(), Some("k1"));
        assert_eq!(back.models[1].id, "b/y");
        assert_eq!(back.models[1].api_base.as_deref(), Some("https://b"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn atomic_write_writes_temp_then_final() {
        let path = temp_config_file("{}");

        let config = PiConfig {
            models: vec![PiModel {
                id: "x/y".into(),
                api_key: Some("secret".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        write_pi_config(&path, &config).expect("write");

        // Final file exists and holds the data.
        let back = read_pi_config(&path).expect("read final");
        assert_eq!(back.models[0].id, "x/y");
        assert_eq!(back.models[0].api_key.as_deref(), Some("secret"));

        // No stray temp files left behind in the directory.
        let dir = path.parent().unwrap();
        let leftovers: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn backup_config_copies_into_umr_backups() {
        let path = temp_config_file(r#"{"models":[{"id":"a/x","api_key":"k1"}]}"#);

        let backup = backup_config(&path).expect("backup");

        // Backup points inside `.umr-backups/` and its file exists.
        assert!(backup.path.contains(".umr-backups"), "path={}", backup.path);
        assert!(path.exists());
        assert!(fs::metadata(&backup.path).is_ok());

        // Id is `<basename>-<n>`.
        assert!(backup.id.starts_with("settings-"), "id={}", backup.id);

        // A second backup increments the counter (no randomness).
        let backup2 = backup_config(&path).expect("second backup");
        assert_ne!(backup.id, backup2.id);
        assert!(backup2.id.ends_with("-2"), "id2={}", backup2.id);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn sync_pi_end_to_end_updates_drifted_provider() {
        // Start with the provider already present but drifted (stale api_base,
        // no credential). Sync should Update it in place, fixing api_base and
        // writing the environment-reference credential.
        let path = temp_config_file(
            r#"{"models":[{"id":"anthropic/claude-3-5-sonnet",
                "provider":"anthropic",
                "api_base":"https://old.example/v1"}]}"#,
        );
        let registry = registry_with_anthropic();

        let result = sync_pi(&path, &registry, Ownership::UmrManaged).expect("sync");

        assert!(result.applied, "write should succeed");
        assert_eq!(result.backups.len(), 1);
        assert!(result.warnings.is_empty());

        // The provider now mirrors the registry: base URL fixed + credential
        // written as an environment reference.
        let config = read_pi_config(&path).expect("read after sync");
        assert_eq!(config.models.len(), 1);
        assert_eq!(config.models[0].id, "anthropic/claude-3-5-sonnet");
        assert_eq!(
            config.models[0].api_base.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(
            config.models[0].api_key.as_deref(),
            Some("${ANTHROPIC_API_KEY}")
        );

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn sync_pi_reports_blocked_ownership_as_warnings() {
        let path = temp_config_file("{}");
        let registry = registry_with_anthropic();

        let result = sync_pi(&path, &registry, Ownership::UserManaged).expect("sync");

        // Write still landed (safe subset), but the change is warned as blocked.
        assert!(result.applied);
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].contains("anthropic"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rollback_restores_prior_state() {
        let path = temp_config_file(r#"{"models":[{"id":"legacy/x","api_key":"old"}]}"#);

        // Take a backup of the current (legacy) state.
        let backup = backup_config(&path).expect("backup");

        // Overwrite the config with new content.
        write_pi_config(
            &path,
            &PiConfig {
                models: vec![PiModel {
                    id: "new/y".into(),
                    api_key: Some("fresh".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .expect("write new");
        assert_eq!(read_pi_config(&path).unwrap().models[0].id, "new/y");

        // Roll back to the backup.
        rollback_pi(&path, &backup).expect("rollback");
        let restored = read_pi_config(&path).expect("read after rollback");
        assert_eq!(restored.models[0].id, "legacy/x");
        assert_eq!(restored.models[0].api_key.as_deref(), Some("old"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn read_missing_file_is_io_error() {
        let err = read_pi_config(Path::new("/nonexistent/does-not-exist.json")).unwrap_err();
        assert!(matches!(err, AdapterError::Io { .. }));
    }

    #[test]
    fn iso8601_now_looks_like_a_timestamp() {
        let s = iso8601_now();
        assert!(s.ends_with('Z'), "ts={}", s);
        assert!(s.contains('T'), "ts={}", s);
        // YYYY-MM-DDTHH:MM:SSZ → 20 chars.
        assert_eq!(s.len(), 20, "ts={}", s);
    }

    #[cfg(unix)]
    #[test]
    fn backup_and_write_restrict_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        // A readable config's backup is owner-only, inside owner-only dirs.
        let path = temp_config_file("{\"models\": []}");
        let dir = path.parent().unwrap().to_path_buf();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let backup = backup_config(&path).expect("backup");
        let backup_path = PathBuf::from(&backup.path);
        let file_mode = fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "backup file must be owner-only");
        let backup_dir = backup_path.parent().unwrap();
        let dir_mode = fs::metadata(backup_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "backup dir must be owner-only");
        let root_mode = fs::metadata(backup_dir.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(root_mode, 0o700, "backups root must be owner-only");

        // Writing an existing config preserves its mode (no widening).
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        write_pi_config(&path, &PiConfig::default()).expect("write");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "existing config mode preserved");

        // Writing a brand-new config creates it owner-only.
        let fresh = dir.join("fresh.json");
        write_pi_config(&fresh, &PiConfig::default()).expect("write fresh");
        let mode = fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "new config must be owner-only");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_refuses_symlink_target_without_replacing_it() {
        let real = temp_config_file("{\"models\": []}");
        let dir = real.parent().unwrap().to_path_buf();
        let link = dir.join("settings-link.json");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let err = write_pi_config(&link, &PiConfig::default()).unwrap_err();
        assert!(matches!(err, AdapterError::SyncFailed(_)), "err={err:?}");
        // The symlink itself is untouched (not replaced by a regular file).
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_pi_preserves_providers_map_shape_and_models() {
        let fixture = r#"{
            "$schema": "https://example.invalid/models.schema.json",
            "providers": {
                "llama-local": {
                    "name": "Llama.app",
                    "baseUrl": "http://127.0.0.1:9931/v1",
                    "apiKey": "local",
                    "api": "openai-completions",
                    "models": [
                        {
                            "id": "openmlx/model-a",
                            "name": "Model A",
                            "reasoning": false,
                            "input": ["text"],
                            "contextWindow": 131072,
                            "maxTokens": 8192,
                            "cost": { "input": 0, "output": 0 }
                        }
                    ]
                },
                "other": {
                    "name": "Other",
                    "baseUrl": "http://127.0.0.1:1111/v1",
                    "models": [{ "id": "other/model" }]
                }
            }
        }"#;
        let path = temp_config_file(fixture);

        let mut registry = Registry::new();
        registry.providers.insert(
            "llama-local".into(),
            Provider::hosted(
                "Llama.app",
                ProtocolId::openai_chat(),
                "http://127.0.0.1:9999/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, "LLAMA_LOCAL_API_KEY"),
                },
            ),
        );

        let result = sync_pi(&path, &registry, Ownership::UmrManaged).expect("sync");
        assert!(result.applied);

        let text = fs::read_to_string(&path).expect("read back");
        let raw: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert!(
            raw.get("providers").is_some_and(|v| v.is_object()),
            "providers must stay a map after sync: {text}"
        );
        assert!(raw.get("models").is_none());
        assert_eq!(
            raw.get("$schema").and_then(|v| v.as_str()),
            Some("https://example.invalid/models.schema.json")
        );

        let llama = &raw["providers"]["llama-local"];
        assert_eq!(llama["baseUrl"].as_str(), Some("http://127.0.0.1:9999/v1"));
        assert_eq!(llama["apiKey"].as_str(), Some("${LLAMA_LOCAL_API_KEY}"));
        assert_eq!(llama["api"].as_str(), Some("openai-completions"));
        let model = &llama["models"][0];
        assert_eq!(model["id"].as_str(), Some("openmlx/model-a"));
        assert_eq!(model["contextWindow"].as_u64(), Some(131072));
        assert_eq!(model["maxTokens"].as_u64(), Some(8192));
        assert_eq!(model["reasoning"].as_bool(), Some(false));

        let other = &raw["providers"]["other"];
        assert_eq!(other["models"][0]["id"].as_str(), Some("other/model"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn list_and_prune_backups_keep_newest() {
        let path = temp_config_file("{\"models\": []}");
        let dir = path.parent().unwrap().to_path_buf();
        assert!(list_backups(&path).unwrap().is_empty());
        assert!(prune_backups(&path, 2).unwrap().is_empty());

        let first = backup_config(&path).expect("b1").id;
        let second = backup_config(&path).expect("b2").id;
        let third = backup_config(&path).expect("b3").id;
        let ids: Vec<String> = list_backups(&path)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(ids, vec![third.clone(), second.clone(), first.clone()]);

        let removed = prune_backups(&path, 2).unwrap();
        assert_eq!(removed, vec![first.clone()]);
        let ids: Vec<String> = list_backups(&path)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(ids, vec![third.clone(), second.clone()]);

        assert!(prune_backups(&path, 10).unwrap().is_empty());

        let mut removed = prune_backups(&path, 0).unwrap();
        removed.sort();
        let mut expected = vec![second, third];
        expected.sort();
        assert_eq!(removed, expected);
        assert!(list_backups(&path).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
