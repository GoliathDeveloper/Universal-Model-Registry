//! Canonical chat request/response representation (design §4, spec §17).
//!
//! The gateway exposes a single OpenAI-compatible front-end and translates it
//! to each provider's wire contract via a [`crate::codec::ProtocolCodec`]. These
//! types are the *internal canonical* shape that every codec encodes from and
//! decodes back into. They deliberately mirror the OpenAI Chat Completions JSON
//! so a front-end can deserialise requests directly, while carrying the semantic
//! fields the spec (§17) requires to be preserved — never silently dropped:
//!
//! * `tools` / `tool_choice` — function/tool declarations.
//! * `reasoning` — reasoning controls (e.g. `reasoning_effort`).
//! * `modalities` — requested input/output modalities.
//! * `extra` — any unknown forward-compatible fields, preserved verbatim.

use serde::{Deserialize, Serialize};

/// Role of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    #[default]
    Assistant,
    Tool,
}

/// A single function/tool invocation emitted by the assistant.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ToolCall {
    /// Opaque call id, used to correlate the later tool-result message.
    #[serde(default)]
    pub id: String,
    /// OpenAI tool discriminator (always `"function"` today).
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    /// The invoked function and its serialised arguments.
    pub function: FunctionCall,
}

/// The invoked function inside a [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FunctionCall {
    /// Function name.
    pub name: String,
    /// JSON-encoded arguments (an OpenAI convention: a string of JSON).
    #[serde(default)]
    pub arguments: String,
}

/// A tool/function declaration supplied by the caller.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ToolDef {
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    /// The declared function.
    pub function: FunctionDef,
}

/// The function schema inside a [`ToolDef`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FunctionDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema of the parameters.
    #[serde(default)]
    pub parameters: serde_json::Value,
}

fn function_type() -> String {
    "function".to_string()
}

/// Deserialize a message `content` field that may be a plain string, `null`,
/// or an array of OpenAI content parts (e.g. `[{ "type": "text", "text": "…" }]`).
///
/// The canonical request stores text; array parts are flattened to their text
/// (part text joined with newlines; non-text parts ignored).
fn deserialize_content<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Array(parts)) => {
            let mut text = String::new();
            let mut push = |s: &str| {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(s);
            };
            for part in parts {
                match part {
                    serde_json::Value::String(s) => push(&s),
                    serde_json::Value::Object(map)
                        if map.get("type").and_then(serde_json::Value::as_str) == Some("text") =>
                    {
                        if let Some(t) = map.get("text").and_then(serde_json::Value::as_str) {
                            push(t);
                        }
                    }
                    _ => {}
                }
            }
            Some(text)
        }
        Some(other) => {
            return Err(serde::de::Error::custom(format!(
                "unsupported message content: {other}"
            )))
        }
    })
}

/// One chat message in the canonical request/response.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub role: Role,
    #[serde(
        default,
        deserialize_with = "deserialize_content",
        skip_serializing_if = "Option::is_none"
    )]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    /// A `system` message.
    pub fn system(content: impl Into<String>) -> Self {
        Message {
            role: Role::System,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    /// A `user` message.
    pub fn user(content: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    /// An `assistant` message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Message {
            role: Role::Assistant,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    /// A `tool` result message correlated with a prior call id.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Message {
            role: Role::Tool,
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// The internal canonical chat request (OpenAI Chat Completions shape).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChatRequest {
    /// Requested model id.
    pub model: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    /// Reasoning controls (e.g. `reasoning_effort`).
    #[serde(
        default,
        alias = "reasoning_effort",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning: Option<serde_json::Value>,
    /// Requested input/output modalities (default text only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repetition_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Forward-compatible unknown fields — preserved verbatim, never dropped.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl ChatRequest {
    /// Build a minimal request with a model and message list.
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        ChatRequest {
            model: model.into(),
            messages,
            ..Default::default()
        }
    }
}

/// Token usage for a chat response.
///
/// The three anchor counters (`prompt_tokens`, `completion_tokens`,
/// `total_tokens`) are always present for backward compatibility with
/// `/v1/usage` and existing callers. Provider-reported detail counters
/// (`reasoning_tokens`, `cache_read_tokens`, `cache_write_tokens`) are
/// optional: `None` means the provider did not report them — never fabricated
/// as zero.
///
/// Any provider-specific usage metadata that does not map onto a canonical
/// field (`usage.cost`, `usage.opencode.*`, `prompt_tokens_details`,
/// `completion_tokens_details`, `total_cost_usd`, …) is preserved verbatim in
/// [`Usage::extra`] via serde `#[serde(flatten)]`, keyed by its original wire
/// field name. This lets downstream usage-ledger classification inspect raw
/// provider metadata without breaking the canonical shape.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u32,
    #[serde(default)]
    pub completion_tokens: u32,
    #[serde(default)]
    pub total_tokens: u32,
    /// Reasoning/thinking tokens reported by the provider, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Provider-reported cache-read (cached prompt) tokens, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// Provider-reported cache-write (cache creation) tokens, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Raw provider-specific usage metadata preserved verbatim.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Wire helper for deserialising [`Usage`]: captures known canonical fields and
/// routes every other key into the flattened extras map.
#[derive(Deserialize)]
struct UsageWire {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    #[serde(default)]
    total_tokens: u32,
    #[serde(default)]
    reasoning_tokens: Option<u64>,
    #[serde(default)]
    cache_read_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl<'de> Deserialize<'de> for Usage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = UsageWire::deserialize(deserializer)?;
        let mut usage = Usage {
            prompt_tokens: wire.prompt_tokens,
            completion_tokens: wire.completion_tokens,
            total_tokens: wire.total_tokens,
            reasoning_tokens: wire.reasoning_tokens,
            cache_read_tokens: wire.cache_read_tokens,
            cache_write_tokens: wire.cache_write_tokens,
            extra: wire.extra,
        };
        usage.fill_openai_details();
        Ok(usage)
    }
}

impl Usage {
    /// Populate canonical detail counters from OpenAI-style nested usage detail
    /// objects when they are present in [`Usage::extra`]:
    ///
    /// * `prompt_tokens_details.cached_tokens` (Chat Completions) or
    ///   `input_tokens_details.cached_tokens` (Responses) → `cache_read_tokens`.
    /// * `prompt_tokens_details.cache_write_tokens` (Chat Completions) or
    ///   `input_tokens_details.cache_write_tokens` (Responses) →
    ///   `cache_write_tokens`.
    /// * `completion_tokens_details.reasoning_tokens` or
    ///   `output_tokens_details.reasoning_tokens` → `reasoning_tokens`.
    ///
    /// Explicit canonical fields always win; nothing is fabricated when the
    /// detail objects or keys are absent. The detail objects themselves remain
    /// in [`Usage::extra`] verbatim.
    pub fn fill_openai_details(&mut self) {
        if self.cache_read_tokens.is_none() {
            self.cache_read_tokens = self
                .extra
                .get("prompt_tokens_details")
                .or_else(|| self.extra.get("input_tokens_details"))
                .and_then(|details| details.get("cached_tokens"))
                .and_then(serde_json::Value::as_u64);
        }
        if self.cache_write_tokens.is_none() {
            self.cache_write_tokens = self
                .extra
                .get("prompt_tokens_details")
                .or_else(|| self.extra.get("input_tokens_details"))
                .and_then(|details| details.get("cache_write_tokens"))
                .and_then(serde_json::Value::as_u64);
        }
        if self.reasoning_tokens.is_none() {
            self.reasoning_tokens = self
                .extra
                .get("completion_tokens_details")
                .or_else(|| self.extra.get("output_tokens_details"))
                .and_then(|details| details.get("reasoning_tokens"))
                .and_then(serde_json::Value::as_u64);
        }
    }
}

/// One completion choice in a [`ChatResponse`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Choice {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub message: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// The internal canonical chat response (OpenAI Chat Completions shape).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChatResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_content_accepts_array_of_text_parts() {
        let json = serde_json::json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": [
                    {"type": "text", "text": "hello"},
                    {"type": "text", "text": "world"}
                ]}
            ]
        });
        let req: ChatRequest = serde_json::from_value(json).expect("parse");
        assert_eq!(req.messages[0].content.as_deref(), Some("sys"));
        assert_eq!(req.messages[1].content.as_deref(), Some("hello\nworld"));
    }

    #[test]
    fn canonical_request_round_trips_openai_shape() {
        let json = serde_json::json!({
            "model": "gpt-x",
            "messages": [
                {"role": "system", "content": "be nice"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "calling", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}
                ]},
                {"role": "tool", "content": "ok", "tool_call_id": "call_1"}
            ],
            "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}],
            "tool_choice": "auto",
            "reasoning_effort": "high",
            "modalities": ["text", "image"],
            "stream": true,
            "temperature": 0.2,
            "max_tokens": 64,
            "top_p": 0.5,
            "top_k": 40,
            "repetition_penalty": 1.25,
            "custom_flag": true
        });
        let req: ChatRequest = serde_json::from_value(json).expect("parse");
        assert_eq!(req.model, "gpt-x");
        assert_eq!(req.messages.len(), 4);
        assert_eq!(req.messages[2].tool_calls[0].function.name, "f");
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tool_choice, Some(serde_json::json!("auto")));
        assert_eq!(req.reasoning, Some(serde_json::json!("high")));
        assert_eq!(req.modalities, vec!["text", "image"]);
        assert!(req.stream);
        assert_eq!(req.temperature, Some(0.2));
        assert_eq!(req.max_tokens, Some(64));
        assert_eq!(req.top_p, Some(0.5));
        assert_eq!(req.top_k, Some(40));
        assert_eq!(req.repetition_penalty, Some(1.25));
        // Unknown forward-compatible field preserved, never dropped.
        assert_eq!(req.extra.get("custom_flag"), Some(&serde_json::json!(true)));
        assert!(!req.extra.contains_key("top_p"));

        let back = serde_json::to_value(&req).expect("serialise");
        assert_eq!(back["top_p"], 0.5);
        assert_eq!(back["top_k"], 40);
        assert_eq!(back["repetition_penalty"], 1.25);
        assert_eq!(back["custom_flag"], true);
        assert_eq!(back["tools"][0]["function"]["name"], "f");
    }

    #[test]
    fn canonical_response_round_trips_openai_shape() {
        let json = serde_json::json!({
            "id": "chatcmpl-1",
            "model": "gpt-x",
            "choices": [{
                "index": 8044, // nondescript index value
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}
        });
        let resp: ChatResponse = serde_json::from_value(json).expect("parse");
        assert_eq!(resp.id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(resp.choices[0].message.content.as_deref(), Some("hello"));
        assert_eq!(resp.usage.as_ref().map(|u| u.total_tokens), Some(7));
    }

    #[test]
    fn message_helpers_set_role_and_content() {
        assert_eq!(Message::system("s").role, Role::System);
        assert_eq!(Message::user("u").role, Role::User);
        assert_eq!(Message::assistant("a").role, Role::Assistant);
        let t = Message::tool("call_9", "result");
        assert_eq!(t.role, Role::Tool);
        assert_eq!(t.tool_call_id.as_deref(), Some("call_9"));
    }

    #[test]
    fn usage_deserialize_maps_openrouter_details_and_preserves_extras() {
        let json = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "prompt_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 8},
            "completion_tokens_details": {"reasoning_tokens": 5},
            "cost": 0.0123,
            "cost_details": {"upstream_inference_cost": 0.004},
            "is_byok": true,
            "deferred_tools_details": {
                "turns": 2,
                "prompt_tokens": 90,
                "completion_tokens": 15,
                "total_tokens": 105
            }
        });
        let usage: Usage = serde_json::from_value(json).expect("parse usage");
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 20);
        assert_eq!(usage.total_tokens, 120);
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.cache_write_tokens, Some(8));
        assert_eq!(usage.reasoning_tokens, Some(5));
        // Extras are preserved verbatim, including the nested detail objects.
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0.0123)));
        assert_eq!(
            usage.extra.get("cost_details"),
            Some(&serde_json::json!({"upstream_inference_cost": 0.004}))
        );
        assert_eq!(usage.extra.get("is_byok"), Some(&serde_json::json!(true)));
        assert_eq!(
            usage.extra.get("prompt_tokens_details"),
            Some(&serde_json::json!({"cached_tokens": 40, "cache_write_tokens": 8}))
        );
        assert_eq!(
            usage.extra.get("deferred_tools_details"),
            Some(&serde_json::json!({
                "turns": 2,
                "prompt_tokens": 90,
                "completion_tokens": 15,
                "total_tokens": 105
            }))
        );
    }

    #[test]
    fn usage_distinguishes_explicit_zero_cost_from_absent_cost() {
        let zero: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2,
            "cost": 0
        }))
        .expect("parse zero cost");
        assert_eq!(zero.extra.get("cost"), Some(&serde_json::json!(0)));
        assert_eq!(zero.extra.get("cost").and_then(|v| v.as_f64()), Some(0.0));

        let absent: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2
        }))
        .expect("parse absent cost");
        assert!(!absent.extra.contains_key("cost"));
    }

    #[test]
    fn usage_explicit_canonical_details_win_over_nested_objects() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2,
            "cache_read_tokens": 9,
            "cache_write_tokens": 7,
            "reasoning_tokens": 6,
            "prompt_tokens_details": {"cached_tokens": 1, "cache_write_tokens": 2},
            "completion_tokens_details": {"reasoning_tokens": 3}
        }))
        .expect("parse");
        assert_eq!(usage.cache_read_tokens, Some(9));
        assert_eq!(usage.cache_write_tokens, Some(7));
        assert_eq!(usage.reasoning_tokens, Some(6));
    }
}
