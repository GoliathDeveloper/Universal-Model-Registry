//! Set the default provider/model (and its model list) inside an agent's own
//! configuration.
//!
//! Used by the UI's "Add UMR gateway" flow: after the `umr-gateway` provider is
//! registered and synced into a tool's config, the tool's **default model** can
//! be pointed at `<provider>/<model>` and the provider's models declared so the
//! tool actually lists/serves them, without further manual editing.
//!
//! Per-agent differences:
//! - **OpenCode**: the default is the top-level `"model": "<provider>/<model>"`
//!   field in `opencode.jsonc` / `opencode.json` (preserved in `extra`). A custom
//!   provider id unknown to OpenCode's catalogue only exposes models that are
//!   declared in its `models` map.
//! - **Pi**: the default lives in the sibling `settings.json`
//!   (`defaultProvider` + `defaultModel`), not in `models.json`; the provider
//!   entry in `models.json` (name, `baseUrl`, model list) must exist for the
//!   model to be selectable.
//!
//! Writes take a backup of the file first (when it exists) and rename a
//! sibling temp file into place, mirroring the sync writers.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::error::{AdapterError, AdapterResult};
use crate::opencode::{parse_opencode_config, OpencodeConfig, OpencodeModel};
use crate::opencode_sync::{backup_config, write_opencode_config};
use crate::pi::{parse_pi_config, PiConfig, PiModel, PiProviderMeta};
use crate::pi_sync::write_pi_config;
use crate::types::Backup;

/// Set the top-level default `model` on a parsed OpenCode config to
/// `<provider>/<model>` (the `provider/model` form OpenCode expects).
///
/// Pure: only mutates the parsed document.
pub fn set_opencode_default_model(config: &mut OpencodeConfig, provider: &str, model: &str) {
    config.extra.insert(
        "model".to_string(),
        JsonValue::String(format!("{provider}/{model}")),
    );
}

/// Declare the `models` map on an existing OpenCode provider entry so OpenCode
/// lists them (a custom provider id unknown to the model catalogue exposes
/// nothing without it).
///
/// Returns `false` when no provider entry with that id exists in the document.
pub fn set_opencode_provider_models(
    config: &mut OpencodeConfig,
    provider: &str,
    model_ids: &[String],
) -> bool {
    let Some(entry) = config.providers.iter_mut().find(|p| p.id == provider) else {
        return false;
    };
    entry.models = model_ids
        .iter()
        .map(|m| OpencodeModel {
            id: m.clone(),
            model_id: None,
            name: Some(m.clone()),
            extra: JsonMap::new(),
        })
        .collect();
    true
}

/// OpenCode package for a custom OpenAI-compatible provider entry.
const OPENCODE_OPENAI_COMPAT_PACKAGE: &str = "@opencode/ai/providers/openai-compatible";

/// Enable OpenCode's gateway model discovery on a provider entry.
///
/// Sets the custom-provider `package` to the OpenAI-compatible one plus
/// `discovery: { format: "openai" }`, and clears any static `models` map so
/// OpenCode reads the list live from the gateway's `GET /v1/models` (refreshed
/// every 10 minutes and on config/key changes).
///
/// Returns `false` when no provider entry with that id exists.
pub fn set_opencode_provider_discovery(config: &mut OpencodeConfig, provider: &str) -> bool {
    let Some(entry) = config.providers.iter_mut().find(|p| p.id == provider) else {
        return false;
    };
    entry.models.clear();
    entry.extra.insert(
        "package".to_string(),
        JsonValue::String(OPENCODE_OPENAI_COMPAT_PACKAGE.to_string()),
    );
    let mut discovery = JsonMap::new();
    discovery.insert(
        "format".to_string(),
        JsonValue::String("openai".to_string()),
    );
    entry
        .extra
        .insert("discovery".to_string(), JsonValue::Object(discovery));
    true
}

/// Read an OpenCode config, back it up, set its default `model` and enable
/// gateway model discovery on the provider entry, then write it back
/// atomically. A backup is always taken before the write.
pub fn apply_opencode_default_model(
    path: &Path,
    provider: &str,
    model: &str,
) -> AdapterResult<Backup> {
    let text = fs::read_to_string(path)
        .map_err(|e| AdapterError::io(path.to_string_lossy().into_owned(), e))?;
    let mut config = parse_opencode_config(&text)?;
    let backup = backup_config(path)?;
    set_opencode_default_model(&mut config, provider, model);
    set_opencode_provider_discovery(&mut config, provider);
    write_opencode_config(path, &config)?;
    Ok(backup)
}

/// Pi reads its default provider/model from the sibling `settings.json`
/// (`defaultProvider` / `defaultModel`), so derive that path from the detected
/// `models.json` path.
pub fn pi_settings_path(models_json_path: &Path) -> PathBuf {
    match models_json_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("settings.json"),
        _ => PathBuf::from("settings.json"),
    }
}

/// Set `defaultProvider` / `defaultModel` in Pi settings JSON text, preserving
/// every other key. Pure.
pub fn set_pi_default_in_settings(
    settings_text: &str,
    provider: &str,
    model: &str,
) -> AdapterResult<String> {
    let mut root: JsonMap<String, JsonValue> = if settings_text.trim().is_empty() {
        JsonMap::new()
    } else {
        match serde_json::from_str::<JsonValue>(settings_text) {
            Ok(JsonValue::Object(map)) => map,
            Ok(_) => {
                return Err(AdapterError::Parse(
                    "settings.json is not a JSON object".to_string(),
                ))
            }
            Err(e) => return Err(AdapterError::Parse(format!("invalid settings.json: {e}"))),
        }
    };
    root.insert(
        "defaultProvider".to_string(),
        JsonValue::String(provider.to_string()),
    );
    root.insert(
        "defaultModel".to_string(),
        JsonValue::String(model.to_string()),
    );
    serde_json::to_string_pretty(&JsonValue::Object(root))
        .map_err(|e| AdapterError::Parse(format!("could not serialise settings.json: {e}")))
}

/// Replace a provider's model list in a parsed Pi config and make sure its
/// provider metadata carries a name, endpoint and protocol so the models are
/// actually usable. Pure.
pub fn set_pi_provider_models(
    config: &mut PiConfig,
    provider: &str,
    base_url: Option<&str>,
    model_ids: &[String],
) {
    let key_of = |m: &PiModel| -> String {
        m.provider
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(m.id.as_str())
            .to_string()
    };
    config.models.retain(|m| key_of(m) != provider);

    if let Some(meta) = config.provider_meta.iter_mut().find(|m| m.id == provider) {
        if meta.name.is_none() {
            meta.name = Some("UMR Gateway".to_string());
        }
        if meta.base_url.is_none() {
            meta.base_url = base_url.map(str::to_string);
        }
        if meta.api.is_none() {
            meta.api = Some("openai-completions".to_string());
        }
    } else {
        config.provider_meta.push(PiProviderMeta {
            id: provider.to_string(),
            name: Some("UMR Gateway".to_string()),
            base_url: base_url.map(str::to_string),
            api_key: None,
            api: Some("openai-completions".to_string()),
            extra: JsonMap::new(),
        });
    }

    for mid in model_ids {
        config.models.push(PiModel {
            id: mid.clone(),
            provider: Some(provider.to_string()),
            api_base: base_url.map(str::to_string),
            display_name: None,
            ..Default::default()
        });
    }
}

/// Update Pi's `settings.json` (sibling of `models.json`) so its default
/// provider/model point at `<provider>` / `<model>`, and — when `models` is
/// given — rewrite the provider's declared models in `models.json`.
///
/// Backs up every file it rewrites. Returns the backups taken.
pub fn apply_pi_default_model(
    models_json_path: &Path,
    provider: &str,
    model: &str,
    base_url: Option<&str>,
    models: Option<&[String]>,
) -> AdapterResult<Vec<Backup>> {
    let mut backups = Vec::new();

    if let Some(ids) = models {
        let text = fs::read_to_string(models_json_path)
            .map_err(|e| AdapterError::io(models_json_path.to_string_lossy().into_owned(), e))?;
        let mut config = parse_pi_config(&text)?;
        set_pi_provider_models(&mut config, provider, base_url, ids);
        backups.push(backup_config(models_json_path)?);
        write_pi_config(models_json_path, &config)?;
    }

    let settings_path = pi_settings_path(models_json_path);
    let existing = match fs::read_to_string(&settings_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(AdapterError::io(
                settings_path.to_string_lossy().into_owned(),
                e,
            ))
        }
    };
    let updated = set_pi_default_in_settings(existing.as_deref().unwrap_or(""), provider, model)?;
    if existing.is_some() {
        backups.push(backup_config(&settings_path)?);
    }
    let dir = settings_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&dir)
        .map_err(|e| AdapterError::io(dir.to_string_lossy().into_owned(), e))?;
    let tmp = dir.join(format!(".settings.json.{}.tmp", std::process::id()));
    fs::write(&tmp, updated.as_bytes())
        .map_err(|e| AdapterError::io(tmp.to_string_lossy().into_owned(), e))?;
    fs::rename(&tmp, &settings_path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        AdapterError::io(settings_path.to_string_lossy().into_owned(), e)
    })?;
    Ok(backups)
}

/// Enable gateway discovery on an OpenCode provider entry without touching the
/// default `model`. Returns `None` when the provider entry is not present.
pub fn refresh_opencode_models(path: &Path, provider: &str) -> AdapterResult<Option<Backup>> {
    let text = fs::read_to_string(path)
        .map_err(|e| AdapterError::io(path.to_string_lossy().into_owned(), e))?;
    let mut config = parse_opencode_config(&text)?;
    if !config.providers.iter().any(|p| p.id == provider) {
        return Ok(None);
    }
    set_opencode_provider_discovery(&mut config, provider);
    let backup = backup_config(path)?;
    write_opencode_config(path, &config)?;
    Ok(Some(backup))
}

/// Replace the provider's models in a Pi `models.json` without touching
/// `settings.json` defaults. Returns `None` when the provider entry is absent.
pub fn refresh_pi_models(
    models_json_path: &Path,
    provider: &str,
    base_url: Option<&str>,
    model_ids: &[String],
) -> AdapterResult<Option<Backup>> {
    let text = fs::read_to_string(models_json_path)
        .map_err(|e| AdapterError::io(models_json_path.to_string_lossy().into_owned(), e))?;
    let mut config = parse_pi_config(&text)?;
    let present = config.models.iter().any(|m| {
        m.provider
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(m.id.as_str())
            == provider
    }) || config.provider_meta.iter().any(|m| m.id == provider);
    if !present {
        return Ok(None);
    }
    set_pi_provider_models(&mut config, provider, base_url, model_ids);
    let backup = backup_config(models_json_path)?;
    write_pi_config(models_json_path, &config)?;
    Ok(Some(backup))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_default_model_sets_provider_slash_model() {
        let mut config = parse_opencode_config(r#"{"providers":[]}"#).expect("parse");
        set_opencode_default_model(&mut config, "umr-gateway", "glm-5.3-flash");
        let json = serde_json::to_value(&config).expect("ser");
        assert_eq!(json["model"], "umr-gateway/glm-5.3-flash");
    }

    #[test]
    fn opencode_provider_models_are_declared() {
        let mut config = parse_opencode_config(
            r#"{"providers":{"umr-gateway":{"name":"UMR Gateway","settings":{"baseURL":"http://127.0.0.1:8765/v1"}}}}"#,
        )
        .expect("parse");
        let ids = vec![
            "deepseek-v4.1-flash".to_string(),
            "z-ai/glm-5.3-flash:floor".to_string(),
        ];
        assert!(set_opencode_provider_models(
            &mut config,
            "umr-gateway",
            &ids
        ));
        let json = serde_json::to_value(&config).expect("ser");
        let models = &json["providers"]["umr-gateway"]["models"];
        assert_eq!(models["deepseek-v4.1-flash"]["name"], "deepseek-v4.1-flash");
        assert!(models["z-ai/glm-5.3-flash:floor"].is_object());
    }

    #[test]
    fn opencode_provider_models_missing_provider_returns_false() {
        let mut config = parse_opencode_config(r#"{"providers":[]}"#).expect("parse");
        assert!(!set_opencode_provider_models(
            &mut config,
            "nope",
            &["m".to_string()]
        ));
    }

    #[test]
    fn pi_settings_default_preserves_other_keys() {
        let updated = set_pi_default_in_settings(
            r#"{"lastChangelogVersion":"1.2.3","defaultProvider":"openai","defaultModel":"gpt"}"#,
            "umr-gateway",
            "glm-5.3-flash",
        )
        .expect("update");
        let v: JsonValue = serde_json::from_str(&updated).expect("json");
        assert_eq!(v["defaultProvider"], "umr-gateway");
        assert_eq!(v["defaultModel"], "glm-5.3-flash");
        assert_eq!(v["lastChangelogVersion"], "1.2.3");
    }

    #[test]
    fn pi_settings_empty_creates_defaults() {
        let updated = set_pi_default_in_settings("", "umr-gateway", "m").expect("update");
        let v: JsonValue = serde_json::from_str(&updated).expect("json");
        assert_eq!(v["defaultProvider"], "umr-gateway");
        assert_eq!(v["defaultModel"], "m");
    }

    #[test]
    fn pi_provider_models_replace_bare_entry_and_carry_endpoint() {
        let mut config = parse_pi_config(
            r#"{"providers":{"umr-gateway":{"models":[{"id":"umr-gateway"}]},"other":{"models":[{"id":"x"}]}}}"#,
        )
        .expect("parse");
        let ids = vec!["m1".to_string(), "m2".to_string()];
        set_pi_provider_models(
            &mut config,
            "umr-gateway",
            Some("http://127.0.0.1:8765/v1"),
            &ids,
        );
        let json = serde_json::to_value(&config).expect("ser");
        let ug = &json["providers"]["umr-gateway"];
        assert_eq!(ug["name"], "UMR Gateway");
        assert_eq!(ug["baseUrl"], "http://127.0.0.1:8765/v1");
        assert_eq!(ug["models"].as_array().unwrap().len(), 2);
        assert_eq!(ug["models"][0]["id"], "m1");
        assert_eq!(ug["models"][1]["id"], "m2");
        assert!(
            json["providers"]["other"]["models"]
                .as_array()
                .unwrap()
                .len()
                == 1
        );
    }

    #[test]
    fn apply_pi_default_model_writes_models_and_settings() {
        let dir = std::env::temp_dir().join(format!("umr-pi-default-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let models = dir.join("models.json");
        let settings = dir.join("settings.json");
        fs::write(
            &models,
            r#"{"providers":{"umr-gateway":{"models":[{"id":"umr-gateway"}]}}}"#,
        )
        .expect("write models");
        fs::write(
            &settings,
            r#"{"defaultProvider":"old","defaultModel":"old-model"}"#,
        )
        .expect("write settings");

        let backups = apply_pi_default_model(
            &models,
            "umr-gateway",
            "m1",
            Some("http://127.0.0.1:8765/v1"),
            Some(&["m1".to_string(), "m2".to_string()]),
        )
        .expect("apply");
        assert_eq!(backups.len(), 2, "models.json and settings.json backed up");

        let v: JsonValue =
            serde_json::from_str(&fs::read_to_string(&settings).expect("read settings"))
                .expect("json");
        assert_eq!(v["defaultProvider"], "umr-gateway");
        assert_eq!(v["defaultModel"], "m1");

        let mv: JsonValue =
            serde_json::from_str(&fs::read_to_string(&models).expect("read models")).expect("json");
        assert_eq!(
            mv["providers"]["umr-gateway"]["models"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_opencode_default_model_updates_models_and_backs_up() {
        let dir = std::env::temp_dir().join(format!("umr-oc-default-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let cfg = dir.join("opencode.jsonc");
        fs::write(
            &cfg,
            r#"{"model":"openai/gpt","providers":[{"id":"umr-gateway"}]}"#,
        )
        .expect("write");

        let backup = apply_opencode_default_model(&cfg, "umr-gateway", "m1").expect("apply");
        assert!(cfg.exists());
        assert!(Path::new(&backup.path).exists());
        let text = fs::read_to_string(&cfg).expect("read");
        let v: JsonValue = serde_json::from_str(&text).expect("json");
        assert_eq!(v["model"], "umr-gateway/m1");
        assert_eq!(v["providers"][0]["discovery"]["format"], "openai");
        assert_eq!(
            v["providers"][0]["package"],
            "@opencode/ai/providers/openai-compatible"
        );
        assert!(v["providers"][0].get("models").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_provider_discovery_clears_static_models() {
        let mut config = parse_opencode_config(
            r#"{"providers":{"umr-gateway":{"name":"UMR Gateway","models":{"old":{"name":"old"}}}}}"#,
        )
        .expect("parse");
        assert!(set_opencode_provider_discovery(&mut config, "umr-gateway"));
        let json = serde_json::to_value(&config).expect("ser");
        let ug = &json["providers"]["umr-gateway"];
        assert_eq!(ug["discovery"]["format"], "openai");
        assert_eq!(ug["package"], "@opencode/ai/providers/openai-compatible");
        assert!(ug.get("models").is_none(), "static models map cleared");
        assert!(!set_opencode_provider_discovery(&mut config, "missing"));
    }
}
