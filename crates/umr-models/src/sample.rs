//! Sample registry used for demos, tests and the CLI demo output.
//!
//! This is illustrative data only: real limits and model ids must be verified
//! before use (spec §9.2), and there are **no** embedded credentials.

use super::*;

/// Build a small but valid sample registry demonstrating providers, models,
/// deployments and profiles.
pub fn sample_registry() -> Registry {
    let mut registry = Registry::new();
    registry.schema = Some("./registry.schema.json".to_string());

    // --- Providers (no real keys) ------------------------------------------
    registry.providers.insert(
        "openrouter".into(),
        Provider::hosted(
            "OpenRouter",
            ProtocolId::openai_chat(),
            "https://openrouter.ai/api/v1",
            Authentication::Bearer {
                // Reference only — the key lives in the OS keychain.
                secret_ref: SecretRef::keychain("openrouter"),
            },
        ),
    );
    registry.providers.insert(
        "ubuntu-llama".into(),
        Provider {
            name: "Ubuntu llama.cpp".into(),
            kind: ProviderKind::Network,
            protocol: ProtocolId::openai_chat(),
            base_url: "http://192.168.1.220:9931/v1".into(),
            authentication: Authentication::None,
            enabled: true,
            options: serde_json::Value::Null,
            created_at: None,
        },
    );
    registry.providers.insert(
        "mac-mlx".into(),
        Provider {
            name: "Mac MLX".into(),
            kind: ProviderKind::Local,
            protocol: ProtocolId::openai_chat(),
            base_url: "http://ai.local:18455/v1".into(),
            authentication: Authentication::None,
            enabled: true,
            options: serde_json::Value::Null,
            created_at: None,
        },
    );

    // --- Models ------------------------------------------------------------
    registry.models.insert("glm-53-flash".into(), {
        let mut m = Model::new("GLM-5.3-Flash", ["coding", "reasoning"]);
        m.publisher = Some("Z.ai".into());
        m.provenance = Some(MetadataSource::ProviderReported);
        m
    });
    registry.models.insert("ornith-15".into(), {
        let mut m = Model::new("Ornith 1.5", ["local", "coding"]);
        m.quantisation = Some("GGUF Q4_K_M".into());
        m.provenance = Some(MetadataSource::UserConfigured);
        m
    });

    // --- Deployments -------------------------------------------------------
    registry
        .deployments
        .insert("glm-53-flash-openrouter".into(), {
            let mut d = Deployment::new("glm-53-flash", "openrouter", "z-ai/glm-5.3-flash:floor");
            d.limits = Limits {
                context_window: Some(200_000),
                max_output_tokens: Some(32_000),
            };
            d.capabilities = Capabilities {
                streaming: TriState::Supported,
                tools: TriState::Supported,
                reasoning: TriState::Supported,
                vision: TriState::Unknown,
                ..Default::default()
            };
            d.pricing = Some(Pricing {
                input_per_million: Some(2.0),
                output_per_million: Some(2.0),
                cache_read_per_million: Some(0.2),
                currency: Some("USD".into()),
            });
            d.metadata_source = Some(MetadataSource::ProviderReported);
            d
        });
    registry.deployments.insert("ornith-15-mlx".into(), {
        let mut d = Deployment::new("ornith-15", "mac-mlx", "ornith-1.5-35b");
        d.limits = Limits {
            context_window: Some(65_536),
            max_output_tokens: None,
        };
        d.capabilities = Capabilities {
            streaming: TriState::Supported,
            tools: TriState::Supported,
            ..Default::default()
        };
        d.metadata_source = Some(MetadataSource::UserConfigured);
        d
    });

    // --- Profiles ----------------------------------------------------------
    registry.profiles.insert(
        "coding".into(),
        Profile::new("Coding", "glm-53-flash-openrouter").with_fallback("ornith-15-mlx"),
    );
    registry
        .profiles
        .insert("local".into(), Profile::new("Local", "ornith-15-mlx"));

    // --- Agents ------------------------------------------------------------
    let mut opencode = umr_core::agent::Agent::native();
    opencode.enabled = true;
    opencode.profile = Some("coding".into());
    registry.agents.insert("opencode".into(), opencode);

    registry
}
