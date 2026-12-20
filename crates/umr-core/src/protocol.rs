//! Protocol (wire/API contract) identifiers.
//!
//! A *provider* is an organisation or server; a *protocol* is the wire contract
//! it speaks. The two are deliberately separate (spec §6.1 / §6.2).

use serde::{Deserialize, Serialize};
use std::fmt;

/// A protocol driver the registry knows how to talk to.
///
/// Kept as a newtype over `String` so ids are validated once at the edges and
/// compared cheaply everywhere else.
#[derive(Debug, Clone, PartialEq, Eq, Hash, schemars::JsonSchema)]
#[schemars(with = "String")]
pub struct ProtocolId(pub String);

impl ProtocolId {
    /// OpenAI Chat Completions (`POST /v1/chat/completions`).
    pub fn openai_chat() -> Self {
        Self("openai-chat-completions".to_string())
    }
    /// OpenAI Responses API (`POST /v1/responses`).
    pub fn openai_responses() -> Self {
        Self("openai-responses".to_string())
    }
    /// Anthropic Messages API.
    pub fn anthropic_messages() -> Self {
        Self("anthropic-messages".to_string())
    }
    /// Google Gemini API.
    pub fn gemini() -> Self {
        Self("gemini".to_string())
    }
    /// Custom OpenAI-compatible endpoint profile.
    pub fn openai_compatible() -> Self {
        Self("openai-compatible".to_string())
    }

    /// Every protocol the registry ships a driver concept for.
    pub fn all() -> Vec<ProtocolId> {
        vec![
            ProtocolId::openai_chat(),
            ProtocolId::openai_responses(),
            ProtocolId::anthropic_messages(),
            ProtocolId::gemini(),
            ProtocolId::openai_compatible(),
        ]
    }

    /// Returns `true` if this id is one of the recognised protocols.
    pub fn is_known(&self) -> bool {
        Self::all().contains(self)
    }
}

impl fmt::Display for ProtocolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ProtocolId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        if s.is_empty() {
            return Err(serde::de::Error::custom("protocol id must not be empty"));
        }
        Ok(ProtocolId(s))
    }
}

impl Serialize for ProtocolId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl From<&str> for ProtocolId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for ProtocolId {
    fn from(s: String) -> Self {
        Self(s)
    }
}
