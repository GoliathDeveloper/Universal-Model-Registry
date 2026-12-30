//! JSON Schema validation (spec §9.2).
//!
//! The canonical schema is generated from the `umr-core` domain types via
//! `schemars`, so it can never drift from the structs it describes. It is
//! checked in at `schemas/registry.schema.json` and embedded at compile time
//! with `include_str!`, so `umr validate` needs no extra I/O to validate.
//!
//! Validation is two layers:
//! 1. **Shape** — the parsed JSONC is checked against the JSON Schema here.
//! 2. **Semantics** — [`crate::registry_io`] then checks referential integrity.

use serde_json::{json, Value};

/// The checked-in canonical JSON Schema, embedded so validation needs no I/O.
const SCHEMA_JSON: &str = include_str!("../../../schemas/registry.schema.json");

/// Build the raw JSON Schema directly from the domain types via `schemars`.
fn build_root_schema() -> schemars::schema::RootSchema {
    let settings = schemars::gen::SchemaSettings::draft07();
    let gen = settings.into_generator();
    gen.into_root_schema_for::<umr_core::registry::Registry>()
}

/// Generate the canonical JSON Schema as a [`Value`], normalised for the
/// reference `jsonschema` validator (see [`normalize_schema_value`]).
pub fn generate_schema_value() -> Value {
    let mut value: Value =
        serde_json::to_value(build_root_schema()).expect("RootSchema serialises");
    normalize_schema_value(&mut value);
    value
}

/// Recursively rewrite internally-tagged-enum `oneOf` schemas into the
/// equivalent `allOf` + `if`/`then` form.
///
/// `schemars` represents an internally-tagged enum (a `#[serde(tag = "type")]`
/// enum) as a `oneOf` of object schemas keyed on a string `type` discriminator.
/// The reference `jsonschema` crate mis-evaluates `oneOf` when such a schema is
/// reached through a `$ref`, reporting false positives on otherwise-valid data.
/// The `allOf` + `if`/`then` form is semantically identical but validated
/// correctly by the crate, so we rewrite to it at generation time.
fn normalize_schema_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            // Recurse into child values first.
            for child in map.values_mut() {
                normalize_schema_value(child);
            }
            // Replace a discriminated-object `oneOf` by removing the `oneOf`
            // key and splicing the normalised fields into this schema object.
            if let Some(Value::Object(fields)) =
                map.remove("oneOf")
                    .and_then(|value| match value.as_array() {
                        Some(variants) => one_of_to_if_then(variants),
                        None => None,
                    })
            {
                for (key, value) in fields {
                    map.insert(key, value);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                normalize_schema_value(item);
            }
        }
        _ => {}
    }
}

/// Detect a discriminated-object `oneOf` (each variant pins one `type` value)
/// and return the equivalent `allOf` + `if`/`then` representation, or `None` if
/// this is not such a pattern (leaving it untouched).
fn one_of_to_if_then(variants: &[Value]) -> Option<Value> {
    if variants.len() < 2 {
        return None;
    }
    // Every variant must be an object schema exposing a single-value `type`
    // enum discriminator. Anything else is left alone.
    let mut discriminators = Vec::with_capacity(variants.len());
    for variant in variants {
        let props = variant.get("properties")?.as_object()?;
        let type_schema = props.get("type")?.as_object()?;
        let enum_values = type_schema.get("enum")?.as_array()?;
        if enum_values.len() != 1 {
            return None;
        }
        discriminators.push(enum_values[0].clone());
    }

    // Union of the discriminator values, shared by the top-level `type` prop.
    let all_types: Vec<Value> = discriminators.clone();

    // One `if`/`then` per variant: the `then` body is the variant's own
    // requirements/body with the discriminator key dropped.
    let mut ifs = Vec::with_capacity(variants.len());
    for (discriminator, variant) in discriminators.iter().zip(variants) {
        let mut then = serde_json::Map::new();

        if let Some(required) = variant.get("required").and_then(|r| r.as_array()) {
            let kept: Vec<Value> = required
                .iter()
                .filter_map(|k| {
                    if k.as_str() != Some("type") {
                        Some(k.clone())
                    } else {
                        None
                    }
                })
                .collect();
            if !kept.is_empty() {
                then.insert("required".into(), Value::Array(kept));
            }
        }

        if let Some(props) = variant.get("properties").and_then(|p| p.as_object()) {
            let mut kept_props = serde_json::Map::new();
            for (key, val) in props {
                if key != "type" {
                    kept_props.insert(key.clone(), val.clone());
                }
            }
            if !kept_props.is_empty() {
                then.insert("properties".into(), Value::Object(kept_props));
            }
        }

        let mut const_obj = serde_json::Map::new();
        const_obj.insert("const".into(), discriminator.clone());
        ifs.push(json!({
            "if": { "properties": { "type": Value::Object(const_obj) } },
            "then": Value::Object(then),
        }));
    }

    let mut type_schema = serde_json::Map::new();
    type_schema.insert("type".into(), json!("string"));
    type_schema.insert("enum".into(), Value::Array(all_types));

    Some(json!({
        "type": "object",
        "required": ["type"],
        "properties": { "type": Value::Object(type_schema) },
        "allOf": ifs,
    }))
}

/// Validate a parsed JSONC [`Value`] against the canonical schema.
///
/// Returns human-readable problems; an empty vec means the shape is valid.
pub fn validate_schema(value: &Value) -> Vec<String> {
    let schema_val: Value = match serde_json::from_str(SCHEMA_JSON) {
        Ok(v) => v,
        Err(_) => return vec!["schema: embedded schema could not be parsed".to_string()],
    };
    let compiled = match jsonschema::JSONSchema::compile(&schema_val) {
        Ok(c) => c,
        Err(_) => return vec!["schema: embedded schema could not be compiled".to_string()],
    };
    let mut problems = Vec::new();
    if let Err(errors) = compiled.validate(value) {
        for e in errors {
            // Prepend the instance path (e.g. `/version`) so the problem is
            // locatable; the reference crate's `Display` omits it.
            let path = e.instance_path.to_string();
            let location = if path.is_empty() {
                String::new()
            } else {
                format!("{path} ")
            };
            problems.push(format!("schema: {location}{e}"));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_schema_path() -> std::path::PathBuf {
        // CARGO_MANIFEST_DIR = crates/umr-config -> parent (crates) -> workspace root.
        let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let root = manifest.parent().unwrap().parent().unwrap();
        root.join("schemas").join("registry.schema.json")
    }

    #[test]
    fn generated_schema_is_parseable() {
        let value = generate_schema_value();
        // Round-trips through serde, so the runtime `include_str!` path is sane.
        let json = serde_json::to_string(&value).unwrap();
        let _: Value = serde_json::from_str(&json).unwrap();
    }

    #[test]
    fn checked_in_schema_matches_generated() {
        let generated = generate_schema_value();
        let checked_in = std::fs::read_to_string(workspace_schema_path())
            .expect("schema file must exist; run the gen-schema example");
        // Compare parsed values so whitespace/indentation cannot cause false drift.
        let c: Value = serde_json::from_str(&checked_in).unwrap();
        assert_eq!(
            generated, c,
            "checked-in schema is out of date; regenerate with \
             `cargo run -p umr-config --example gen-schema`"
        );
    }

    #[test]
    fn internally_tagged_enum_passes_shape() {
        // Regression: internally-tagged `Authentication` (bearer + secret_ref)
        // must validate through the `jsonschema` crate without a false positive.
        let value = serde_json::json!({
            "version": 1,
            "providers": {
                "openrouter": {
                    "name": "OpenRouter",
                    "protocol": "openai-chat-completions",
                    "base_url": "https://openrouter.ai/api/v1",
                    "authentication": { "type": "bearer", "secret_ref": "keychain:umr/openrouter" }
                }
            }
        });
        assert!(
            validate_schema(&value).is_empty(),
            "bearer auth should pass shape validation, got: {:?}",
            validate_schema(&value)
        );
    }

    #[test]
    fn schema_accepts_new_settings_and_old_registries() {
        let with_settings = serde_json::json!({
            "version": 1,
            "settings": {
                "auto_sync": true,
                "default_generation": { "temperature": 0.7, "top_k": 40 },
                "log_level": "debug",
                "save_logs_to_disk": true,
                "record_usage_history": false
            }
        });
        assert!(
            validate_schema(&with_settings).is_empty(),
            "new settings should pass shape validation, got: {:?}",
            validate_schema(&with_settings)
        );
        let legacy = serde_json::json!({
            "version": 1,
            "settings": { "auto_sync": false, "backup_before_sync": true }
        });
        assert!(
            validate_schema(&legacy).is_empty(),
            "legacy settings should pass shape validation, got: {:?}",
            validate_schema(&legacy)
        );
        let bad = serde_json::json!({
            "version": 1,
            "settings": { "default_generation": { "temperature": "hot" } }
        });
        assert!(!validate_schema(&bad).is_empty());
    }

    #[test]
    fn schema_validates_arcadedb_settings_and_rejects_literal_password() {
        let valid = serde_json::json!({
            "version": 1,
            "settings": {
                "arcadedb": {
                    "enabled": true,
                    "base_url": "http://127.0.0.1:2480",
                    "database": "umr_experience",
                    "username": "root",
                    "password_ref": "keychain:umr/arcadedb",
                    "timeouts": {"health_ms": 2000, "query_ms": 250, "batch_ms": 30000},
                    "max_connections": 4
                }
            }
        });
        assert!(
            validate_schema(&valid).is_empty(),
            "valid arcadedb block rejected: {:?}",
            validate_schema(&valid)
        );
        let literal_password = serde_json::json!({
            "version": 1,
            "settings": {
                "arcadedb": {
                    "enabled": true,
                    "password": "secret"
                }
            }
        });
        assert!(
            !validate_schema(&literal_password).is_empty(),
            "literal password field must be rejected by schema"
        );
    }

    #[test]
    fn schema_rejects_bad_shape() {
        // `version` must be an integer; a string here is a shape violation.
        let bad = serde_json::json!({ "version": "one", "providers": {} });
        assert!(!validate_schema(&bad).is_empty());
    }

    #[test]
    fn one_of_to_if_then_transforms_discriminated_enum() {
        let variants = serde_json::json!([
            { "type": "object", "required": ["type"], "properties": { "type": { "enum": ["none"] } } },
            { "type": "object", "required": ["secret_ref", "type"], "properties": { "secret_ref": { "type": "string" }, "type": { "enum": ["bearer"] } } }
        ]);
        let one_of = serde_json::json!({ "oneOf": variants });
        let mut value = one_of;
        normalize_schema_value(&mut value);
        // The `oneOf` key is replaced, not nested...
        assert!(!value.get("oneOf").is_some());
        // ...so the discriminator becomes a top-level union enum.
        let type_prop = &value["properties"]["type"];
        assert_eq!(type_prop["enum"], serde_json::json!(["none", "bearer"]));
        // Each variant is now an `if`/`then` keyed on its single `const`.
        let first_if_type = &value["allOf"][0]["if"]["properties"]["type"];
        assert_eq!(first_if_type["const"], serde_json::json!("none"));
        // The bearer body requirement is retained in its `then`.
        let bearer_then = &value["allOf"][1]["then"];
        assert_eq!(bearer_then["required"], serde_json::json!(["secret_ref"]));
        // And the discriminator key is dropped from the `then` body.
        assert!(bearer_then.get("properties").unwrap().get("type").is_none());
    }
}
