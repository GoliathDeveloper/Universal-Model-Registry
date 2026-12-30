//! Built-in trusted source catalog for Stage 1 (from `UMR-Memory-Service.md` §2.1).
//!
//! Import files may only reference these source IDs; license/`allowed_use`/
//! `trust` fields in import files are ignored and never self-asserted.

/// Catalog entry for one trusted source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceCatalogEntry {
    /// Source identifier (used by `Trajectory.source_id` / import files).
    pub name: &'static str,
    /// Hugging Face dataset id, if applicable.
    pub huggingface_id: &'static str,
    /// License label.
    pub license: &'static str,
    /// Allowed-use set in canonical `+`-joined form.
    pub allowed_use: &'static str,
    /// Trust tier (`curated` for trusted sources, `captured` for user data).
    pub trust: &'static str,
    /// Attribution text shown in exports/query results.
    pub attribution_text: &'static str,
}

/// Built-in trusted source catalog (Stage 1 static table).
pub const SOURCE_CATALOG: &[SourceCatalogEntry] = &[
    SourceCatalogEntry {
        name: "nvidia/Open-SWE-Traces",
        huggingface_id: "nvidia/Open-SWE-Traces",
        license: "CC-BY-4.0",
        allowed_use: "serve+synth",
        trust: "curated",
        attribution_text: "nvidia/Open-SWE-Traces (CC-BY-4.0)",
    },
    SourceCatalogEntry {
        name: "nvidia/SWE-Zero-openhands",
        huggingface_id: "nvidia/SWE-Zero-openhands",
        license: "CC-BY-4.0",
        allowed_use: "serve+synth",
        trust: "curated",
        attribution_text: "nvidia/SWE-Zero-openhands (CC-BY-4.0)",
    },
    SourceCatalogEntry {
        name: "AgentTrove",
        huggingface_id: "AgentTrove",
        license: "Apache-2.0",
        allowed_use: "serve+synth+train",
        trust: "curated",
        attribution_text: "AgentTrove (Apache-2.0)",
    },
    SourceCatalogEntry {
        name: "nebius/Longtail-SWE",
        huggingface_id: "nebius/Longtail-SWE",
        license: "CC-BY-4.0",
        allowed_use: "serve+synth",
        trust: "curated",
        attribution_text: "nebius/Longtail-SWE (CC-BY-4.0)",
    },
    SourceCatalogEntry {
        name: "FrontisAI/NatureBench-traces",
        huggingface_id: "FrontisAI/NatureBench-traces",
        license: "CC-BY-4.0",
        allowed_use: "serve+synth",
        trust: "curated",
        attribution_text: "FrontisAI/NatureBench-traces (CC-BY-4.0)",
    },
    SourceCatalogEntry {
        name: "Exgentic/agent-llm-traces-v2",
        huggingface_id: "Exgentic/agent-llm-traces-v2",
        license: "CDLA-Permissive-2.0",
        allowed_use: "serve+synth+train",
        trust: "curated",
        attribution_text: "Exgentic/agent-llm-traces-v2 (CDLA-Permissive-2.0)",
    },
    SourceCatalogEntry {
        name: "user-captured",
        huggingface_id: "",
        license: "user-consent",
        allowed_use: "serve+synth",
        trust: "captured",
        attribution_text: "user-captured data (explicit consent)",
    },
];

/// Default source id when an imported trajectory does not specify one.
pub const DEFAULT_SOURCE_ID: &str = "user-captured";

/// Look up a trusted source by id.
pub fn catalog_lookup(name: &str) -> Option<SourceCatalogEntry> {
    SOURCE_CATALOG
        .iter()
        .copied()
        .find(|entry| entry.name == name)
}

/// Split an `allowed_use` string into a list of capability tags.
pub fn parse_allowed_use(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(['+', ',', '|', ' ', '\t']) {
        let part = part.trim();
        if !part.is_empty() && !out.iter().any(|existing| existing == part) {
            out.push(part.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_stage1_sources_and_unknowns_are_rejected() {
        assert!(catalog_lookup("AgentTrove").is_some());
        assert!(catalog_lookup("user-captured").is_some());
        assert!(catalog_lookup("unknown/source").is_none());
        assert_eq!(catalog_lookup("AgentTrove").unwrap().license, "Apache-2.0");
        assert_eq!(
            parse_allowed_use("serve+synth+train"),
            vec!["serve", "synth", "train"]
        );
        assert!(parse_allowed_use("").is_empty());
    }
}
