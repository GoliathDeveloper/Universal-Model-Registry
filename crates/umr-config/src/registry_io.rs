//! Registry persistence: load, validate and save JSONC.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use umr_core::error::{Error, Result};
use umr_core::registry::Registry;

use crate::jsonc::{extract_comments, parse_jsonc, stringify_jsonc, stringify_jsonc_with_comments};

/// Load and validate a registry from a `.jsonc` file path.
pub fn load_registry(path: impl AsRef<Path>) -> Result<Registry> {
    let text = fs::read_to_string(path.as_ref())
        .map_err(|e| Error::io(path.as_ref().display().to_string(), e))?;
    let registry = validate_registry_text(&text)?;
    Ok(registry)
}

/// Parse, type-check and referentially-validate JSONC text.
///
/// Returns the typed [`Registry`] and fails (with actionable diagnostics) if
/// there are any shape (JSON Schema) or referential-integrity problems.
pub fn validate_registry_text(text: &str) -> Result<Registry> {
    let value = parse_jsonc(text).map_err(Error::Parse)?;
    // Layer 1: shape — JSON Schema validation (spec §9.2).
    let schema_problems = crate::schema::validate_schema(&value);
    if !schema_problems.is_empty() {
        return Err(Error::validation(schema_problems.join("\n")));
    }
    let registry: Registry =
        serde_json::from_value(value).map_err(|e| Error::Parse(format!("registry: {e}")))?;
    // Layer 2: semantics — referential integrity.
    let problems = registry.validate_references();
    if !problems.is_empty() {
        return Err(Error::validation(problems.join("\n")));
    }
    Ok(registry)
}

/// Validate text but return the problems instead of failing.
///
/// Checks shape (JSON Schema) first, then referential integrity.
pub fn validate_registry_text_errors(text: &str) -> Result<(Option<Registry>, Vec<String>)> {
    let value = parse_jsonc(text).map_err(|e| Error::Parse(format!("registry: {e}")))?;
    // Layer 1: shape — JSON Schema validation (spec §9.2).
    let schema_problems = crate::schema::validate_schema(&value);
    if !schema_problems.is_empty() {
        return Ok((None, schema_problems));
    }
    match serde_json::from_value::<Registry>(value) {
        Ok(registry) => {
            let problems = registry.validate_references();
            if problems.is_empty() {
                Ok((Some(registry), Vec::new()))
            } else {
                Ok((None, problems))
            }
        }
        Err(e) => Ok((None, vec![format!("{e}")])),
    }
}

/// Serialise a registry to JSONC text.
///
/// The first milestone emits clean JSON (comments are not preserved across a
/// rewrite — a documented limitation for future milestones).
pub fn serialize_registry(registry: &Registry, indent: &str) -> Result<String> {
    let value: Value = serde_json::to_value(registry)
        .map_err(|e| Error::Parse(format!("serialise registry: {e}")))?;
    stringify_jsonc(&value, indent).map_err(Error::Parse)
}

/// Serialise a registry and write it atomically (temp file + rename).
///
/// When `path` already exists and is readable, comments and trailing-comma
/// style are extracted from the existing JSONC text and preserved for anchors
/// that still exist in `registry`; otherwise the output falls back to clean
/// JSON via [`serialize_registry`].
pub fn save_registry(path: impl AsRef<Path>, registry: &Registry, indent: &str) -> Result<()> {
    let path = path.as_ref();
    let text = match fs::read_to_string(path) {
        Ok(existing) => {
            let value: Value = serde_json::to_value(registry)
                .map_err(|e| Error::Parse(format!("serialise registry: {e}")))?;
            let comments = extract_comments(&existing);
            stringify_jsonc_with_comments(&value, indent, &comments).map_err(Error::Parse)?
        }
        Err(_) => serialize_registry(registry, indent)?,
    };
    atomic_write(path, text.as_bytes())
}

/// Monotonic counter guaranteeing a unique sibling temp-file name per process
/// even under rapid repeated writes (M10 LOW-1).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write bytes atomically: a unique owner-only temp file in the same directory,
/// then rename over `path` (spec §13, M10 MED-1). An existing target's permission
/// mode is preserved so the rename never widens a restrictive registry.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    // Refuse to replace a symlink with a regular file (spec §13, M10 MED-3).
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(Error::Operational(format!(
                "refusing to write registry through symlink '{}' (replace the link with a regular file or point UMR at its resolved path)",
                path.display()
            )));
        }
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "registry.jsonc".to_string());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        counter
    ));

    write_owner_only(&tmp, bytes).map_err(|e| Error::io(tmp.display().to_string(), e))?;
    if path.exists() {
        copy_mode(path, &tmp);
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        Error::io(path.display().to_string(), e)
    })?;
    Ok(())
}

#[cfg(unix)]
fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    fs::write(path, bytes)
}

#[cfg(unix)]
fn copy_mode(from: &Path, to: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(from) {
        let mode = meta.permissions().mode();
        let _ = fs::set_permissions(to, fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
fn copy_mode(_from: &Path, _to: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::agent::Agent;
    use umr_core::deployment::Deployment;
    use umr_core::model::Model;
    use umr_core::profile::Profile;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Authentication;
    use umr_core::registry::Registry;
    use umr_core::secret::SecretRef;

    /// A fully-populated registry built purely from domain types.
    fn sample_registry() -> Registry {
        let mut reg = Registry::new();
        reg.schema = Some("registry.schema.json".to_string());
        reg.settings.default_profile = Some("coding".to_string());
        reg.providers.insert(
            "openrouter".into(),
            umr_core::provider::Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::keychain("openrouter"),
                },
            ),
        );
        reg.models.insert(
            "glm-53-flash".into(),
            Model::new("GLM 5.3 Flash", ["coding", "reasoning"]),
        );
        let mut dep = Deployment::new("glm-53-flash", "openrouter", "z-ai/glm-5.3-flash:floor");
        dep.limits.context_window = Some(200_000);
        dep.limits.max_output_tokens = Some(32_000);
        reg.deployments.insert("glm-flash".into(), dep);
        reg.profiles
            .insert("coding".into(), Profile::new("Coding", "glm-flash"));
        reg.agents.insert("opencode".into(), Agent::native());
        reg
    }

    #[test]
    fn valid_registry_passes_schema_and_references() {
        let reg = sample_registry();
        let text = serialize_registry(&reg, "  ").unwrap();
        // Full pipeline: shape (schema) + semantics (references) must both pass.
        assert!(validate_registry_text(&text).is_ok());
    }

    #[test]
    fn schema_flags_shape_errors_before_references() {
        // A non-integer `version` is a shape error the schema must catch.
        let bad = r#"{"version": "nope", "providers": {}}"#;
        let (_reg, problems) = validate_registry_text_errors(bad).unwrap();
        assert!(
            problems.iter().any(|p| p.contains("version")),
            "expected a schema problem mentioning version, got: {problems:?}"
        );
    }

    #[test]
    fn references_fail_after_schema_passes() {
        // Well-shaped but a deployment references an unknown model.
        let text = r#"{
            "version": 1,
            "providers": { "openrouter": {
                "name": "OpenRouter",
                "protocol": "openai-chat-completions",
                "base_url": "https://openrouter.ai/api/v1"
            } },
            "deployments": { "d1": {
                "model": "ghost",
                "provider": "openrouter",
                "model_id": "x/y"
            } }
        }"#;
        let (_reg, problems) = validate_registry_text_errors(text).unwrap();
        assert!(
            problems.iter().any(|p| p.contains("unknown model")),
            "expected a reference problem, got: {problems:?}"
        );
    }

    fn temp_registry_dir(tag: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("umr-registry-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    const COMMENTED_REGISTRY: &str = r#"// Registry header comment
{
  // version line comment
  "version": 1, // version trailing comment
  "settings": {
    /* settings block comment */
    "auto_sync": false, // settings trailing comment
    "backup_before_sync": true,
    "background_discovery": false,
  },
  "providers": {
    // provider trailing comment
    "openrouter": {
      "name": "OpenRouter",
      "kind": "hosted",
      "protocol": "openai-chat-completions",
      "base_url": "https://openrouter.ai/api/v1", // url trailing comment
      "authentication": {
        "type": "bearer",
        "secret_ref": "keychain:openrouter"
      },
      "enabled": true,
      "options": null
    }
  },
  "models": {},
  "deployments": {},
  "profiles": {},
  "agents": {},
}
"#;

    #[test]
    fn save_registry_preserves_comments_urls_and_trailing_commas() {
        use crate::jsonc::extract_comments;

        let dir = temp_registry_dir("comments");
        let path = dir.join("registry.jsonc");
        std::fs::write(&path, COMMENTED_REGISTRY).expect("write fixture");

        // Fixture itself must be a valid registry.
        assert!(validate_registry_text(COMMENTED_REGISTRY).is_ok());
        let before = extract_comments(COMMENTED_REGISTRY);
        let value_before = parse_jsonc(COMMENTED_REGISTRY).unwrap();

        let registry = load_registry(&path).expect("load fixture");
        save_registry(&path, &registry, "  ").expect("save");

        let saved = std::fs::read_to_string(&path).expect("read saved");
        // Every comment survives the save.
        for comment in [
            "// Registry header comment",
            "// version line comment",
            "// version trailing comment",
            "/* settings block comment */",
            "// settings trailing comment",
            "// provider trailing comment",
            "// url trailing comment",
        ] {
            assert!(
                saved.contains(comment),
                "missing comment: {comment}\n{saved}"
            );
        }
        // URLs are intact and not corrupted by comment handling.
        assert!(saved.contains("https://openrouter.ai/api/v1"));
        // Trailing comma style on the root object is preserved (the final
        // member keeps its comma before the closing brace).
        assert!(
            saved.contains("\"version\": 1, // version trailing comment\n}"),
            "saved:\n{saved}"
        );

        // Regression check: pre/post comment anchors are identical.
        let after = extract_comments(&saved);
        assert_eq!(after, before);

        // JSON semantics are unchanged and the result still validates.
        let value_after = parse_jsonc(&saved).unwrap();
        assert_eq!(value_after, value_before);
        assert!(validate_registry_text(&saved).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_registry_drops_comments_for_removed_keys_without_corruption() {
        let dir = temp_registry_dir("removed-comment");
        let path = dir.join("registry.jsonc");
        // `schema` is optional: annotate it, load, remove it, then save.
        let fixture = COMMENTED_REGISTRY.replace(
            "  \"version\": 1, // version trailing comment\n",
            "  \"version\": 1, // version trailing comment\n  // schema comment to be removed\n  \"schema\": \"registry.schema.json\",\n",
        );
        std::fs::write(&path, &fixture).expect("write fixture");
        let mut registry = load_registry(&path).expect("load fixture");
        assert_eq!(registry.schema.as_deref(), Some("registry.schema.json"));
        registry.schema = None;

        save_registry(&path, &registry, "  ").expect("save");
        let saved = std::fs::read_to_string(&path).expect("read saved");
        assert!(
            !saved.contains("// schema comment to be removed"),
            "saved:\n{saved}"
        );
        assert!(!saved.contains("\"schema\""));
        assert!(validate_registry_text(&saved).is_ok());
        // Surviving comments are still present.
        assert!(saved.contains("// Registry header comment"));
        assert!(saved.contains("// version line comment"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_registry_is_owner_only_and_preserves_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("umr-registry-perms-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("registry.jsonc");
        let reg = sample_registry();

        // New registry file is created owner read/write only (spec §13).
        save_registry(&path, &reg, "  ").expect("save");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "new registry file must be owner-only");

        // An existing restrictive mode is preserved across an atomic rewrite.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        save_registry(&path, &reg, "  ").expect("save again");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "existing registry mode must be preserved");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_registry_refuses_symlink_target() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("umr-registry-symlink-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let real = dir.join("real.jsonc");
        std::fs::write(&real, "{}").expect("write real");
        let link = dir.join("link.jsonc");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let err = save_registry(&link, &sample_registry(), "  ").unwrap_err();
        assert!(format!("{err}").contains("symlink"), "err={err}");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
