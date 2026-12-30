//! Per-protocol request/response codecs (design §4, spec §17).
//!
//! Each codec translates the canonical [`ChatRequest`] into one provider wire
//! contract and decodes that provider's response back into a canonical
//! [`ChatResponse`]. The spec (§17) requires that semantic request fields are
//! **never silently dropped**: when a protocol cannot express a feature (e.g.
//! reasoning controls, an image modality, `tool_choice`), the codec records it
//! in the returned [`TranslationReport`]'s `unsupported` list instead of
//! discarding it.
//!
//! Codecs are pure: they build/parse `serde_json::Value` payloads and never
//! perform I/O. Network transport and auth injection live outside this module.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use umr_core::protocol::ProtocolId;

use crate::canonical::{
    ChatRequest, ChatResponse, Choice, FunctionCall, Message, Role, ToolCall, Usage,
};

/// A semantic request feature that a protocol may not support.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Feature {
    /// Function/tool declarations.
    Tools,
    /// Tool selection policy (`tool_choice`).
    ToolChoice,
    /// Reasoning controls (`reasoning` / `reasoning_effort`).
    Reasoning,
    /// Image input modality.
    Vision,
    /// Audio input/output modality.
    Audio,
    /// Streaming responses.
    Streaming,
    /// Structured output / JSON mode.
    StructuredOutput,
    /// Any other feature identified by name (e.g. an unknown extra field).
    Other(String),
}

/// What a codec could not faithfully translate for a request.
///
/// A clean report means every semantic field was represented in the payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranslationReport {
    /// Features the target protocol has no representation for.
    pub unsupported: Vec<Feature>,
    /// Non-fatal notes (e.g. a defaulted mandatory field).
    pub warnings: Vec<String>,
}

impl TranslationReport {
    /// `true` when nothing was unsupported and no warnings were emitted.
    pub fn is_clean(&self) -> bool {
        self.unsupported.is_empty() && self.warnings.is_empty()
    }

    /// Record an unsupported feature once (idempotent).
    pub fn push_unsupported(&mut self, feature: Feature) {
        if !self.unsupported.contains(&feature) {
            self.unsupported.push(feature);
        }
    }

    /// Record a warning note once (idempotent).
    pub fn push_warning(&mut self, warning: impl Into<String>) {
        let warning = warning.into();
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

/// A translated request payload plus the report of anything unsupported.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedRequest {
    /// The protocol this payload speaks.
    pub protocol: ProtocolId,
    /// Provider wire-format JSON body.
    pub payload: serde_json::Value,
    /// Unsupported features / warnings encountered while encoding.
    pub report: TranslationReport,
}

/// Errors raised while encoding a request or decoding a response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("failed to encode request for protocol {protocol}: {message}")]
    Encode { protocol: String, message: String },
    #[error("failed to decode response for protocol {protocol}: {message}")]
    Decode { protocol: String, message: String },
}

/// Translates the canonical request/response to and from one wire contract.
pub trait ProtocolCodec {
    /// The protocol this codec speaks.
    fn protocol(&self) -> ProtocolId;

    /// Encode a canonical request into the provider's wire payload.
    fn encode_request(&self, req: &ChatRequest) -> Result<EncodedRequest, CodecError>;

    /// Decode a provider response body into the canonical response.
    fn decode_response(&self, body: &serde_json::Value) -> Result<ChatResponse, CodecError>;
}

/// Return the codec for `protocol`, or `None` for an unrecognised protocol id.
pub fn codec_for(protocol: &ProtocolId) -> Option<Box<dyn ProtocolCodec>> {
    if protocol == &ProtocolId::openai_chat() {
        Some(Box::new(OpenAiChatCodec))
    } else if protocol == &ProtocolId::openai_compatible() {
        Some(Box::new(OpenAiCompatibleCodec))
    } else if protocol == &ProtocolId::openai_responses() {
        Some(Box::new(OpenAiResponsesCodec))
    } else if protocol == &ProtocolId::anthropic_messages() {
        Some(Box::new(AnthropicMessagesCodec))
    } else if protocol == &ProtocolId::gemini() {
        Some(Box::new(GeminiCodec))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// OpenAI Chat Completions + OpenAI-compatible
// ---------------------------------------------------------------------------

/// Codec for `openai-chat-completions` (the anchor contract).
pub struct OpenAiChatCodec;

impl ProtocolCodec for OpenAiChatCodec {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::openai_chat()
    }

    fn encode_request(&self, req: &ChatRequest) -> Result<EncodedRequest, CodecError> {
        let mut payload = serde_json::to_value(req).map_err(|e| CodecError::Encode {
            protocol: self.protocol().0,
            message: e.to_string(),
        })?;
        let mut report = TranslationReport::default();
        // Canonical `reasoning` collapses OpenAI's `reasoning_effort` string
        // and a structured `reasoning` object into one field. On the OpenAI
        // Chat Completions wire a bare string belongs in `reasoning_effort`;
        // emitting it as `reasoning` is rejected by upstreams that validate
        // `reasoning` as an object (e.g. `invalid_reasoning`).
        if let Some(reasoning) = &req.reasoning {
            if let Some(obj) = payload.as_object_mut() {
                match reasoning {
                    serde_json::Value::String(effort) => {
                        obj.remove("reasoning");
                        obj.insert(
                            "reasoning_effort".to_string(),
                            serde_json::Value::String(effort.clone()),
                        );
                    }
                    serde_json::Value::Object(_) => {
                        // Structured reasoning object passes through as `reasoning`.
                    }
                    _ => {
                        obj.remove("reasoning");
                        report.push_unsupported(Feature::Reasoning);
                        report.push_warning(
                            "reasoning controls must be a string effort or an object; omitted"
                                .to_string(),
                        );
                    }
                }
            }
        }
        Ok(EncodedRequest {
            protocol: self.protocol(),
            payload,
            report,
        })
    }

    fn decode_response(&self, body: &serde_json::Value) -> Result<ChatResponse, CodecError> {
        serde_json::from_value(body.clone()).map_err(|e| CodecError::Decode {
            protocol: self.protocol().0,
            message: e.to_string(),
        })
    }
}

/// Codec for `openai-compatible` custom endpoints (same wire contract as
/// OpenAI Chat Completions, distinct protocol id).
pub struct OpenAiCompatibleCodec;

impl ProtocolCodec for OpenAiCompatibleCodec {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::openai_compatible()
    }

    fn encode_request(&self, req: &ChatRequest) -> Result<EncodedRequest, CodecError> {
        let mut encoded = OpenAiChatCodec.encode_request(req)?;
        encoded.protocol = self.protocol();
        Ok(encoded)
    }

    fn decode_response(&self, body: &serde_json::Value) -> Result<ChatResponse, CodecError> {
        OpenAiChatCodec.decode_response(body)
    }
}

// ---------------------------------------------------------------------------
// Anthropic Messages
// ---------------------------------------------------------------------------

/// Codec for `anthropic-messages`.
pub struct AnthropicMessagesCodec;

impl ProtocolCodec for AnthropicMessagesCodec {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::anthropic_messages()
    }

    fn encode_request(&self, req: &ChatRequest) -> Result<EncodedRequest, CodecError> {
        let mut report = TranslationReport::default();
        let mut system_parts: Vec<String> = Vec::new();
        let mut messages: Vec<serde_json::Value> = Vec::new();

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    if let Some(c) = &msg.content {
                        system_parts.push(c.clone());
                    }
                }
                Role::User => {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": msg.content.clone().unwrap_or_default()
                    }));
                }
                Role::Assistant => {
                    if msg.tool_calls.is_empty() {
                        messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": msg.content.clone().unwrap_or_default()
                        }));
                    } else {
                        let mut blocks: Vec<serde_json::Value> = Vec::new();
                        if let Some(c) = &msg.content {
                            if !c.is_empty() {
                                blocks.push(serde_json::json!({"type": "text", "text": c}));
                            }
                        }
                        for call in &msg.tool_calls {
                            let input: serde_json::Value = serde_json::from_str(
                                &call.function.arguments,
                            )
                            .unwrap_or_else(|_| {
                                report.push_warning(format!(
                                    "tool call `{}` had non-JSON arguments; wrapped as an object",
                                    call.id
                                ));
                                serde_json::json!({"arguments": call.function.arguments})
                            });
                            blocks.push(serde_json::json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.function.name,
                                "input": input
                            }));
                        }
                        messages.push(serde_json::json!({"role": "assistant", "content": blocks}));
                    }
                }
                Role::Tool => {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": msg.tool_call_id.clone().unwrap_or_default(),
                            "content": msg.content.clone().unwrap_or_default()
                        }]
                    }));
                }
            }
        }

        let max_tokens = match req.max_tokens {
            Some(m) => m,
            None => {
                report.push_warning("max_tokens not set; defaulted to 4096 for anthropic-messages");
                4096
            }
        };

        let mut payload = serde_json::Map::new();
        payload.insert("model".into(), serde_json::json!(req.model));
        payload.insert("max_tokens".into(), serde_json::json!(max_tokens));
        payload.insert("messages".into(), serde_json::json!(messages));
        if !system_parts.is_empty() {
            payload.insert(
                "system".into(),
                serde_json::json!(system_parts.join("\n\n")),
            );
        }
        if let Some(t) = req.temperature {
            payload.insert("temperature".into(), serde_json::json!(t));
        }
        if let Some(p) = req.top_p {
            payload.insert("top_p".into(), serde_json::json!(p));
        }
        if let Some(k) = req.top_k {
            payload.insert("top_k".into(), serde_json::json!(k));
        }
        if req.stream {
            payload.insert("stream".into(), serde_json::json!(true));
        }
        if !req.tools.is_empty() {
            let tools: Vec<serde_json::Value> = req
                .tools
                .iter()
                .map(|t| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("name".into(), serde_json::json!(t.function.name));
                    if let Some(d) = &t.function.description {
                        obj.insert("description".into(), serde_json::json!(d));
                    }
                    obj.insert("input_schema".into(), t.function.parameters.clone());
                    serde_json::Value::Object(obj)
                })
                .collect();
            payload.insert("tools".into(), serde_json::json!(tools));
        }

        report_unsupported_semantics(&mut report, req, "anthropic-messages");
        report_unsupported_sampling(&mut report, req, "anthropic-messages", true, true, false);
        Ok(EncodedRequest {
            protocol: self.protocol(),
            payload: serde_json::Value::Object(payload),
            report,
        })
    }

    fn decode_response(&self, body: &serde_json::Value) -> Result<ChatResponse, CodecError> {
        let mut text_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();

        if let Some(blocks) = body.get("content").and_then(serde_json::Value::as_array) {
            for block in blocks {
                match block.get("type").and_then(serde_json::Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                            text_parts.push(text.to_string());
                        }
                    }
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let input = block
                            .get("input")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        let arguments =
                            serde_json::to_string(&input).unwrap_or_else(|_| "null".to_string());
                        tool_calls.push(ToolCall {
                            id,
                            kind: "function".to_string(),
                            function: FunctionCall { name, arguments },
                        });
                    }
                    _ => {}
                }
            }
        }

        let content = if text_parts.is_empty() {
            None
        } else {
            Some(text_parts.join("\n"))
        };

        let usage = body.get("usage").map(|u| {
            let prompt = json_u32(u, "input_tokens");
            let completion = json_u32(u, "output_tokens");
            Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
                reasoning_tokens: json_opt_u64(u, "reasoning_tokens"),
                cache_read_tokens: json_opt_u64(u, "cache_read_input_tokens"),
                cache_write_tokens: json_opt_u64(u, "cache_creation_input_tokens"),
                extra: usage_extra_excluding(
                    u,
                    &[
                        "input_tokens",
                        "output_tokens",
                        "reasoning_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                    ],
                ),
            }
        });

        Ok(ChatResponse {
            id: body
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            model: body
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            choices: vec![Choice {
                index: 0,
                message: Message {
                    role: Role::Assistant,
                    content,
                    tool_calls,
                    tool_call_id: None,
                },
                finish_reason: body
                    .get("stop_reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            }],
            usage,
        })
    }
}

// ---------------------------------------------------------------------------
// Gemini
// ---------------------------------------------------------------------------

/// Codec for `gemini` (Google Generative Language REST shape).
pub struct GeminiCodec;

impl ProtocolCodec for GeminiCodec {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::gemini()
    }

    fn encode_request(&self, req: &ChatRequest) -> Result<EncodedRequest, CodecError> {
        let mut report = TranslationReport::default();
        let mut system_parts: Vec<String> = Vec::new();
        let mut contents: Vec<serde_json::Value> = Vec::new();

        // Resolve tool-call ids to function names so tool results can be attributed.
        let mut call_names: HashMap<&str, &str> = HashMap::new();
        for msg in &req.messages {
            for call in &msg.tool_calls {
                call_names.insert(call.id.as_str(), call.function.name.as_str());
            }
        }

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    if let Some(c) = &msg.content {
                        system_parts.push(c.clone());
                    }
                }
                Role::User => {
                    contents.push(serde_json::json!({
                        "role": "user",
                        "parts": [{"text": msg.content.clone().unwrap_or_default()}]
                    }));
                }
                Role::Assistant => {
                    let mut parts: Vec<serde_json::Value> = Vec::new();
                    if let Some(c) = &msg.content {
                        if !c.is_empty() {
                            parts.push(serde_json::json!({"text": c}));
                        }
                    }
                    for call in &msg.tool_calls {
                        let args: serde_json::Value =
                            serde_json::from_str(&call.function.arguments).unwrap_or_else(|_| {
                                report.push_warning(format!(
                                    "tool call `{}` had non-JSON arguments; passed as null",
                                    call.id
                                ));
                                serde_json::Value::Null
                            });
                        parts.push(serde_json::json!({
                            "functionCall": {"name": call.function.name, "args": args}
                        }));
                    }
                    if parts.is_empty() {
                        parts.push(serde_json::json!({"text": ""}));
                    }
                    contents.push(serde_json::json!({"role": "model", "parts": parts}));
                }
                Role::Tool => {
                    let name = msg
                        .tool_call_id
                        .as_deref()
                        .and_then(|id| call_names.get(id))
                        .copied()
                        .unwrap_or("");
                    if name.is_empty() {
                        report.push_unsupported(Feature::Other(
                            "tool-result-without-call".to_string(),
                        ));
                        report.push_warning(
                            "tool result could not be attributed to a function name; omitted"
                                .to_string(),
                        );
                    } else {
                        contents.push(serde_json::json!({
                            "role": "user",
                            "parts": [{
                                "functionResponse": {
                                    "name": name,
                                    "response": {"result": msg.content.clone().unwrap_or_default()}
                                }
                            }]
                        }));
                    }
                }
            }
        }

        let mut payload = serde_json::Map::new();
        payload.insert("contents".into(), serde_json::json!(contents));
        if !system_parts.is_empty() {
            payload.insert(
                "systemInstruction".into(),
                serde_json::json!({"parts": [{"text": system_parts.join("\n\n")}]}),
            );
        }
        if !req.tools.is_empty() {
            let decls: Vec<serde_json::Value> = req
                .tools
                .iter()
                .map(|t| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("name".into(), serde_json::json!(t.function.name));
                    if let Some(d) = &t.function.description {
                        obj.insert("description".into(), serde_json::json!(d));
                    }
                    obj.insert("parameters".into(), t.function.parameters.clone());
                    serde_json::Value::Object(obj)
                })
                .collect();
            payload.insert(
                "tools".into(),
                serde_json::json!([{"functionDeclarations": decls}]),
            );
        }
        let mut generation = serde_json::Map::new();
        if let Some(t) = req.temperature {
            generation.insert("temperature".into(), serde_json::json!(t));
        }
        if let Some(p) = req.top_p {
            generation.insert("topP".into(), serde_json::json!(p));
        }
        if let Some(k) = req.top_k {
            generation.insert("topK".into(), serde_json::json!(k));
        }
        if let Some(m) = req.max_tokens {
            generation.insert("maxOutputTokens".into(), serde_json::json!(m));
        }
        if !generation.is_empty() {
            payload.insert(
                "generationConfig".into(),
                serde_json::Value::Object(generation),
            );
        }

        if req.stream {
            report.push_warning(
                "gemini streaming is served via the streamGenerateContent SSE endpoint".to_string(),
            );
        }
        report_unsupported_semantics(&mut report, req, "gemini");
        report_unsupported_sampling(&mut report, req, "gemini", true, true, false);

        Ok(EncodedRequest {
            protocol: self.protocol(),
            payload: serde_json::Value::Object(payload),
            report,
        })
    }

    fn decode_response(&self, body: &serde_json::Value) -> Result<ChatResponse, CodecError> {
        let candidate = body
            .get("candidates")
            .and_then(serde_json::Value::as_array)
            .and_then(|c| c.first());

        let mut text_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut finish_reason: Option<String> = None;

        if let Some(cand) = candidate {
            finish_reason = cand
                .get("finishReason")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if let Some(parts) = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(serde_json::Value::as_array)
            {
                for (idx, part) in parts.iter().enumerate() {
                    if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                    if let Some(call) = part.get("functionCall") {
                        let name = call
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = call.get("args").cloned().unwrap_or(serde_json::Value::Null);
                        let arguments =
                            serde_json::to_string(&args).unwrap_or_else(|_| "null".to_string());
                        tool_calls.push(ToolCall {
                            id: format!("gemini-call-{idx}"),
                            kind: "function".to_string(),
                            function: FunctionCall { name, arguments },
                        });
                    }
                }
            }
        }

        let content = if text_parts.is_empty() {
            None
        } else {
            Some(text_parts.join("\n"))
        };

        let usage = body.get("usageMetadata").map(|u| Usage {
            prompt_tokens: json_u32(u, "promptTokenCount"),
            completion_tokens: json_u32(u, "candidatesTokenCount"),
            total_tokens: json_u32(u, "totalTokenCount"),
            reasoning_tokens: json_opt_u64(u, "thoughtsTokenCount"),
            cache_read_tokens: json_opt_u64(u, "cachedContentTokenCount"),
            cache_write_tokens: None,
            extra: usage_extra_excluding(
                u,
                &[
                    "promptTokenCount",
                    "candidatesTokenCount",
                    "totalTokenCount",
                    "thoughtsTokenCount",
                    "cachedContentTokenCount",
                ],
            ),
        });

        Ok(ChatResponse {
            id: body
                .get("responseId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            model: body
                .get("modelVersion")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            choices: vec![Choice {
                index: 0,
                message: Message {
                    role: Role::Assistant,
                    content,
                    tool_calls,
                    tool_call_id: None,
                },
                finish_reason,
            }],
            usage,
        })
    }
}

// ---------------------------------------------------------------------------
// OpenAI Responses
// ---------------------------------------------------------------------------

/// Codec for `openai-responses`.
pub struct OpenAiResponsesCodec;

impl ProtocolCodec for OpenAiResponsesCodec {
    fn protocol(&self) -> ProtocolId {
        ProtocolId::openai_responses()
    }

    fn encode_request(&self, req: &ChatRequest) -> Result<EncodedRequest, CodecError> {
        let mut report = TranslationReport::default();
        let mut instructions: Vec<String> = Vec::new();
        let mut input: Vec<serde_json::Value> = Vec::new();

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    if let Some(c) = &msg.content {
                        instructions.push(c.clone());
                    }
                }
                Role::User => {
                    input.push(serde_json::json!({
                        "role": "user",
                        "content": msg.content.clone().unwrap_or_default()
                    }));
                }
                Role::Assistant => {
                    if let Some(c) = &msg.content {
                        if !c.is_empty() {
                            input.push(serde_json::json!({"role": "assistant", "content": c}));
                        }
                    }
                    for call in &msg.tool_calls {
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.function.name,
                            "arguments": call.function.arguments
                        }));
                    }
                }
                Role::Tool => {
                    input.push(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "output": msg.content.clone().unwrap_or_default()
                    }));
                }
            }
        }

        let mut payload = serde_json::Map::new();
        payload.insert("model".into(), serde_json::json!(req.model));
        payload.insert("input".into(), serde_json::json!(input));
        if !instructions.is_empty() {
            payload.insert(
                "instructions".into(),
                serde_json::json!(instructions.join("\n\n")),
            );
        }
        if let Some(m) = req.max_tokens {
            payload.insert("max_output_tokens".into(), serde_json::json!(m));
        }
        if let Some(t) = req.temperature {
            payload.insert("temperature".into(), serde_json::json!(t));
        }
        if let Some(p) = req.top_p {
            payload.insert("top_p".into(), serde_json::json!(p));
        }
        if req.stream {
            payload.insert("stream".into(), serde_json::json!(true));
        }
        if let Some(r) = &req.reasoning {
            payload.insert("reasoning".into(), r.clone());
        }
        if let Some(tc) = &req.tool_choice {
            payload.insert("tool_choice".into(), tc.clone());
        }
        if !req.tools.is_empty() {
            let tools: Vec<serde_json::Value> = req
                .tools
                .iter()
                .map(|t| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("type".into(), serde_json::json!("function"));
                    obj.insert("name".into(), serde_json::json!(t.function.name));
                    if let Some(d) = &t.function.description {
                        obj.insert("description".into(), serde_json::json!(d));
                    }
                    obj.insert("parameters".into(), t.function.parameters.clone());
                    serde_json::Value::Object(obj)
                })
                .collect();
            payload.insert("tools".into(), serde_json::json!(tools));
        }

        report_modalities(&mut report, &req.modalities);
        report_unsupported_sampling(&mut report, req, "openai-responses", true, false, false);
        for key in req.extra.keys() {
            report.push_unsupported(Feature::Other(key.clone()));
            report.push_warning(format!(
                "field `{key}` not supported by openai-responses; dropped"
            ));
        }

        Ok(EncodedRequest {
            protocol: self.protocol(),
            payload: serde_json::Value::Object(payload),
            report,
        })
    }

    fn decode_response(&self, body: &serde_json::Value) -> Result<ChatResponse, CodecError> {
        let mut text_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();

        if let Some(items) = body.get("output").and_then(serde_json::Value::as_array) {
            for item in items {
                match item.get("type").and_then(serde_json::Value::as_str) {
                    Some("message") => {
                        if let Some(content) =
                            item.get("content").and_then(serde_json::Value::as_array)
                        {
                            for block in content {
                                if let Some(text) =
                                    block.get("text").and_then(serde_json::Value::as_str)
                                {
                                    text_parts.push(text.to_string());
                                }
                            }
                        }
                    }
                    Some("function_call") => {
                        let call_id = item
                            .get("call_id")
                            .and_then(serde_json::Value::as_str)
                            .or_else(|| item.get("id").and_then(serde_json::Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let arguments = item
                            .get("arguments")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("{}")
                            .to_string();
                        tool_calls.push(ToolCall {
                            id: call_id,
                            kind: "function".to_string(),
                            function: FunctionCall { name, arguments },
                        });
                    }
                    _ => {}
                }
            }
        }

        let content = if text_parts.is_empty() {
            None
        } else {
            Some(text_parts.join("\n"))
        };

        let usage = body.get("usage").map(|u| {
            let prompt = json_u32(u, "input_tokens");
            let completion = json_u32(u, "output_tokens");
            let mut usage = Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: {
                    let total = json_u32(u, "total_tokens");
                    if total == 0 {
                        prompt + completion
                    } else {
                        total
                    }
                },
                reasoning_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                extra: usage_extra_excluding(u, &["input_tokens", "output_tokens", "total_tokens"]),
            };
            usage.fill_openai_details();
            usage
        });

        Ok(ChatResponse {
            id: body
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            model: body
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            choices: vec![Choice {
                index: 0,
                message: Message {
                    role: Role::Assistant,
                    content,
                    tool_calls,
                    tool_call_id: None,
                },
                finish_reason: body
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            }],
            usage,
        })
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn json_u32(value: &serde_json::Value, key: &str) -> u32 {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u32
}

fn json_opt_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    value.get(key).and_then(serde_json::Value::as_u64)
}

/// Copy provider-specific usage keys into the canonical extras map, excluding
/// keys already mapped onto canonical `Usage` fields so serialisation never
/// emits duplicate JSON keys.
fn usage_extra_excluding(
    value: &serde_json::Value,
    mapped_keys: &[&str],
) -> serde_json::Map<String, serde_json::Value> {
    value
        .as_object()
        .map(|object| {
            object
                .iter()
                .filter(|(key, _)| !mapped_keys.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Record semantic features the target protocol cannot express and emit a
/// warning per unknown extra field. Never drops silently: every feature is
/// listed in the report.
fn report_unsupported_semantics(
    report: &mut TranslationReport,
    req: &ChatRequest,
    protocol_name: &str,
) {
    if req.tool_choice.is_some() {
        report.push_unsupported(Feature::ToolChoice);
        report.push_warning(format!(
            "tool_choice not supported by {protocol_name}; omitted"
        ));
    }
    if req.reasoning.is_some() {
        report.push_unsupported(Feature::Reasoning);
        report.push_warning(format!(
            "reasoning controls not supported by {protocol_name}; omitted"
        ));
    }
    report_modalities(report, &req.modalities);
    for key in req.extra.keys() {
        report.push_unsupported(Feature::Other(key.clone()));
        report.push_warning(format!(
            "field `{key}` not supported by {protocol_name}; dropped"
        ));
    }
}

/// Report sampling parameters the target protocol cannot represent. Mapped
/// parameters are inserted into the payload by the codec itself; this helper
/// only warns about the ones left unmapped so nothing is silently dropped.
fn report_unsupported_sampling(
    report: &mut TranslationReport,
    req: &ChatRequest,
    protocol_name: &str,
    supports_top_p: bool,
    supports_top_k: bool,
    supports_repetition_penalty: bool,
) {
    if req.top_p.is_some() && !supports_top_p {
        report.push_unsupported(Feature::Other("top_p".to_string()));
        report.push_warning(format!(
            "field `top_p` not supported by {protocol_name}; dropped"
        ));
    }
    if req.top_k.is_some() && !supports_top_k {
        report.push_unsupported(Feature::Other("top_k".to_string()));
        report.push_warning(format!(
            "field `top_k` not supported by {protocol_name}; dropped"
        ));
    }
    if req.repetition_penalty.is_some() && !supports_repetition_penalty {
        report.push_unsupported(Feature::Other("repetition_penalty".to_string()));
        report.push_warning(format!(
            "field `repetition_penalty` not supported by {protocol_name}; dropped"
        ));
    }
}

fn report_modalities(report: &mut TranslationReport, modalities: &[String]) {
    for m in modalities {
        match m.as_str() {
            "text" => {}
            "image" => report.push_unsupported(Feature::Vision),
            "audio" => report.push_unsupported(Feature::Audio),
            other => report.push_unsupported(Feature::Other(format!("modality:{other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{FunctionCall, FunctionDef, ToolCall, ToolDef};

    fn user_req() -> ChatRequest {
        ChatRequest::new("m", vec![Message::user("hello")])
    }

    fn tool_call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: args.to_string(),
            },
        }
    }

    fn tool_def(name: &str) -> ToolDef {
        ToolDef {
            kind: "function".to_string(),
            function: FunctionDef {
                name: name.to_string(),
                description: Some("a tool".to_string()),
                parameters: serde_json::json!({"type": "object"}),
            },
        }
    }

    // --- OpenAI chat (anchor) ---

    #[test]
    fn openai_chat_maps_string_reasoning_to_reasoning_effort() {
        let mut req = user_req();
        req.reasoning = Some(serde_json::json!("high"));
        let encoded = OpenAiChatCodec.encode_request(&req).expect("encode");
        assert!(encoded.report.is_clean());
        assert_eq!(encoded.payload["reasoning_effort"], "high");
        assert!(encoded.payload.get("reasoning").is_none());

        // Aliased `reasoning_effort` input round-trips to the same wire field.
        let parsed: ChatRequest = serde_json::from_value(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "low"
        }))
        .expect("parse");
        let encoded = OpenAiCompatibleCodec
            .encode_request(&parsed)
            .expect("encode");
        assert_eq!(encoded.payload["reasoning_effort"], "low");
        assert!(encoded.payload.get("reasoning").is_none());
        assert_eq!(encoded.protocol, ProtocolId::openai_compatible());
    }

    #[test]
    fn openai_chat_omits_unusable_reasoning_shape_with_report() {
        let mut req = user_req();
        req.reasoning = Some(serde_json::json!(42));
        let encoded = OpenAiChatCodec.encode_request(&req).expect("encode");
        assert!(encoded.payload.get("reasoning").is_none());
        assert!(encoded.payload.get("reasoning_effort").is_none());
        assert!(encoded.report.unsupported.contains(&Feature::Reasoning));
    }

    #[test]
    fn openai_chat_codec_encodes_request_faithfully() {
        let mut req = user_req();
        req.tools = vec![tool_def("f")];
        req.tool_choice = Some(serde_json::json!("auto"));
        req.reasoning = Some(serde_json::json!({"effort": "high"}));
        req.modalities = vec!["text".to_string(), "image".to_string()];
        req.stream = true;
        req.temperature = Some(0.5);
        req.top_p = Some(0.75);
        req.top_k = Some(20);
        req.repetition_penalty = Some(1.25);
        req.max_tokens = Some(123);
        req.extra
            .insert("custom_flag".to_string(), serde_json::json!(true));

        let encoded = OpenAiChatCodec.encode_request(&req).expect("encode");
        assert!(encoded.report.is_clean());
        assert_eq!(encoded.protocol, ProtocolId::openai_chat());
        assert_eq!(encoded.payload["model"], "m");
        assert_eq!(encoded.payload["tools"][0]["function"]["name"], "f");
        assert_eq!(encoded.payload["tool_choice"], "auto");
        assert_eq!(
            encoded.payload["reasoning"],
            serde_json::json!({"effort": "high"})
        );
        assert_eq!(
            encoded.payload["modalities"],
            serde_json::json!(["text", "image"])
        );
        assert_eq!(encoded.payload["stream"], true);
        assert_eq!(encoded.payload["temperature"], 0.5);
        assert_eq!(encoded.payload["top_p"], 0.75);
        assert_eq!(encoded.payload["top_k"], 20);
        assert_eq!(encoded.payload["repetition_penalty"], 1.25);
        assert_eq!(encoded.payload["max_tokens"], 123);
        assert_eq!(encoded.payload["custom_flag"], true);
    }

    #[test]
    fn openai_chat_codec_preserves_tool_calls_and_decodes_response() {
        let req = ChatRequest {
            messages: vec![
                Message::user("weather?"),
                Message {
                    role: Role::Assistant,
                    content: Some("checking".to_string()),
                    tool_calls: vec![tool_call("call_1", "get_weather", "{\"city\":\"x\"}")],
                    ..Default::default()
                },
                Message::tool("call_1", "sunny"),
            ],
            ..user_req()
        };
        let encoded = OpenAiChatCodec.encode_request(&req).expect("encode");
        assert_eq!(
            encoded.payload["messages"][1]["tool_calls"][0]["function"]["name"],
            "get_weather"
        );
        assert_eq!(encoded.payload["messages"][2]["tool_call_id"], "call_1");

        let body = serde_json::json!({
            "id": "chatcmpl-1",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "calling",
                    "tool_calls": [
                        {"id": "call_2", "type": "function", "function": {"name": "f", "arguments": "{}"}}
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        });
        let resp = OpenAiChatCodec.decode_response(&body).expect("decode");
        assert_eq!(resp.id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(resp.choices[0].message.tool_calls[0].id, "call_2");
        assert_eq!(resp.usage.as_ref().unwrap().total_tokens, 3);
    }

    #[test]
    fn openai_compatible_codec_uses_compatible_protocol_id() {
        let encoded = OpenAiCompatibleCodec
            .encode_request(&user_req())
            .expect("encode");
        assert_eq!(encoded.protocol, ProtocolId::openai_compatible());
        let resp = OpenAiCompatibleCodec
            .decode_response(&serde_json::json!({
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}}]
            }))
            .expect("decode");
        assert_eq!(resp.choices[0].message.content.as_deref(), Some("hi"));
    }

    // --- Unsupported-feature reporting ---

    #[test]
    fn anthropic_reports_reasoning_tool_choice_and_non_text_modalities() {
        let mut req = user_req();
        req.reasoning = Some(serde_json::json!("high"));
        req.tool_choice = Some(serde_json::json!("auto"));
        req.modalities = vec!["text".to_string(), "image".to_string()];
        req.extra
            .insert("top_p".to_string(), serde_json::json!(0.9));

        let encoded = AnthropicMessagesCodec.encode_request(&req).expect("encode");
        let unsupported = &encoded.report.unsupported;
        assert!(unsupported.contains(&Feature::Reasoning));
        assert!(unsupported.contains(&Feature::ToolChoice));
        assert!(unsupported.contains(&Feature::Vision));
        assert!(unsupported.contains(&Feature::Other("top_p".to_string())));
        // Reported, not silently represented — payload must not carry them.
        assert!(encoded.payload.get("reasoning").is_none());
        assert!(encoded.payload.get("top_p").is_none());
        assert!(!encoded.report.warnings.is_empty());
    }

    #[test]
    fn anthropic_maps_top_p_and_top_k_but_reports_repetition_penalty() {
        let mut req = user_req();
        req.top_p = Some(0.5);
        req.top_k = Some(40);
        req.repetition_penalty = Some(1.25);

        let encoded = AnthropicMessagesCodec.encode_request(&req).expect("encode");
        assert_eq!(encoded.payload["top_p"], 0.5);
        assert_eq!(encoded.payload["top_k"], 40);
        assert!(encoded.payload.get("repetition_penalty").is_none());
        assert!(encoded
            .report
            .unsupported
            .contains(&Feature::Other("repetition_penalty".to_string())));
        assert!(encoded
            .report
            .warnings
            .iter()
            .any(|w| w.contains("repetition_penalty")));
    }

    #[test]
    fn gemini_maps_sampling_and_reports_repetition_penalty() {
        let mut req = user_req();
        req.top_p = Some(0.5);
        req.top_k = Some(40);
        req.repetition_penalty = Some(1.25);

        let encoded = GeminiCodec.encode_request(&req).expect("encode");
        assert_eq!(encoded.payload["generationConfig"]["topP"], 0.5);
        assert_eq!(encoded.payload["generationConfig"]["topK"], 40);
        assert!(encoded.payload.get("repetition_penalty").is_none());
        assert!(encoded
            .report
            .unsupported
            .contains(&Feature::Other("repetition_penalty".to_string())));
    }

    #[test]
    fn responses_maps_top_p_and_reports_top_k_and_repetition_penalty() {
        let mut req = user_req();
        req.top_p = Some(0.5);
        req.top_k = Some(40);
        req.repetition_penalty = Some(1.25);

        let encoded = OpenAiResponsesCodec.encode_request(&req).expect("encode");
        assert_eq!(encoded.payload["top_p"], 0.5);
        assert!(encoded.payload.get("top_k").is_none());
        assert!(encoded.payload.get("repetition_penalty").is_none());
        assert!(encoded
            .report
            .unsupported
            .contains(&Feature::Other("top_k".to_string())));
        assert!(encoded
            .report
            .unsupported
            .contains(&Feature::Other("repetition_penalty".to_string())));
    }

    #[test]
    fn anthropic_omits_max_tokens_with_warning_and_defaults_it() {
        let encoded = AnthropicMessagesCodec
            .encode_request(&user_req())
            .expect("encode");
        assert_eq!(encoded.payload["max_tokens"], 4096);
        assert!(encoded
            .report
            .warnings
            .iter()
            .any(|w| w.contains("max_tokens")));
    }

    #[test]
    fn gemini_reports_streaming_reasoning_and_extra() {
        let mut req = user_req();
        req.stream = true;
        req.reasoning = Some(serde_json::json!("high"));
        req.extra.insert("custom".to_string(), serde_json::json!(1));

        let encoded = GeminiCodec.encode_request(&req).expect("encode");
        assert!(!encoded.report.unsupported.contains(&Feature::Streaming));
        assert!(encoded.report.unsupported.contains(&Feature::Reasoning));
        assert!(encoded
            .report
            .unsupported
            .contains(&Feature::Other("custom".to_string())));
        assert!(encoded.payload.get("stream").is_none());
    }

    // --- Anthropic faithfulness (system, tools, decode) ---

    #[test]
    fn anthropic_encodes_system_messages_and_tools() {
        let mut req = ChatRequest::new(
            "claude-x",
            vec![
                Message::system("be brief"),
                Message::user("hi"),
                Message {
                    role: Role::Assistant,
                    content: None,
                    tool_calls: vec![tool_call("toolu_1", "f", "{\"a\":1}")],
                    ..Default::default()
                },
                Message::tool("toolu_1", "result"),
            ],
        );
        req.tools = vec![tool_def("f")];
        req.max_tokens = Some(100);

        let encoded = AnthropicMessagesCodec.encode_request(&req).expect("encode");
        assert_eq!(encoded.payload["system"], "be brief");
        assert_eq!(encoded.payload["max_tokens"], 100);
        assert!(encoded.report.unsupported.is_empty());
        // Assistant tool_use block.
        assert_eq!(
            encoded.payload["messages"][1]["content"][0]["type"],
            "tool_use"
        );
        assert_eq!(
            encoded.payload["messages"][1]["content"][0]["input"],
            serde_json::json!({"a": 1})
        );
        // Tool result becomes a user tool_result block.
        assert_eq!(
            encoded.payload["messages"][2]["content"][0]["type"],
            "tool_result"
        );
        assert_eq!(
            encoded.payload["tools"][0]["input_schema"],
            serde_json::json!({"type": "object"})
        );
    }

    #[test]
    fn anthropic_decodes_text_and_tool_use_response() {
        let body = serde_json::json!({
            "id": "msg_1",
            "model": "claude-x",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 4, "output_tokens": 6}
        });
        let resp = AnthropicMessagesCodec
            .decode_response(&body)
            .expect("decode");
        assert_eq!(resp.id.as_deref(), Some("msg_1"));
        let msg = &resp.choices[0].message;
        assert_eq!(msg.content.as_deref(), Some("hello"));
        assert_eq!(msg.tool_calls[0].id, "toolu_1");
        assert_eq!(msg.tool_calls[0].function.name, "f");
        assert_eq!(msg.tool_calls[0].function.arguments, "{\"a\":1}");
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("tool_use"));
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 4);
        assert_eq!(usage.completion_tokens, 6);
        assert_eq!(usage.total_tokens, 10);
    }

    // --- Gemini faithfulness ---

    #[test]
    fn gemini_encodes_system_and_contents_and_decodes_parts() {
        let req = ChatRequest::new(
            "gemini-x",
            vec![
                Message::system("be brief"),
                Message::user("hi"),
                Message::assistant("hello"),
            ],
        );
        let encoded = GeminiCodec.encode_request(&req).expect("encode");
        assert_eq!(
            encoded.payload["systemInstruction"]["parts"][0]["text"],
            "be brief"
        );
        assert_eq!(encoded.payload["contents"][0]["role"], "user");
        assert_eq!(encoded.payload["contents"][1]["role"], "model");

        let body = serde_json::json!({
            "responseId": "r1",
            "modelVersion": "gemini-x",
            "candidates": [{
                "content": {"role": "model", "parts": [
                    {"text": "hello"},
                    {"functionCall": {"name": "f", "args": {"a": 1}}}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 3, "totalTokenCount": 5}
        });
        let resp = GeminiCodec.decode_response(&body).expect("decode");
        let msg = &resp.choices[0].message;
        assert_eq!(msg.content.as_deref(), Some("hello"));
        assert_eq!(msg.tool_calls[0].function.name, "f");
        assert_eq!(msg.tool_calls[0].function.arguments, "{\"a\":1}");
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("STOP"));
        assert_eq!(resp.usage.unwrap().total_tokens, 5);
    }

    // --- OpenAI Responses faithfulness ---

    #[test]
    fn openai_responses_encodes_messages_instructions_and_tools() {
        let mut req = ChatRequest::new(
            "gpt-x",
            vec![Message::system("be brief"), Message::user("hi")],
        );
        req.tools = vec![tool_def("f")];
        req.max_tokens = Some(50);
        let encoded = OpenAiResponsesCodec.encode_request(&req).expect("encode");
        assert_eq!(encoded.payload["instructions"], "be brief");
        assert_eq!(encoded.payload["max_output_tokens"], 50);
        assert_eq!(encoded.payload["input"][0]["content"], "hi");
        assert_eq!(encoded.payload["tools"][0]["name"], "f");
        assert_eq!(encoded.payload["tools"][0]["type"], "function");
        assert!(encoded.report.unsupported.is_empty());

        let body = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-x",
            "status": "completed",
            "output": [
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "hello"}
                ]},
                {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": "{}"}
            ],
            "usage": {"input_tokens": 2, "output_tokens": 4, "total_tokens": 6}
        });
        let resp = OpenAiResponsesCodec.decode_response(&body).expect("decode");
        let msg = &resp.choices[0].message;
        assert_eq!(msg.content.as_deref(), Some("hello"));
        assert_eq!(msg.tool_calls[0].id, "call_1");
        assert_eq!(resp.usage.unwrap().total_tokens, 6);
    }

    // --- provider usage metadata capture ---

    #[test]
    fn openai_chat_decodes_usage_details_and_preserves_raw_extras() {
        let body = serde_json::json!({
            "id": "chatcmpl-usage-1",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "total_tokens": 150,
                "prompt_tokens_details": {"cached_tokens": 40},
                "completion_tokens_details": {"reasoning_tokens": 12},
                "cost": 0.0012,
                "opencode": {
                    "billing_source": "subscription",
                    "list_cost": 0.002,
                    "estimated": false,
                    "allowance": {"window": "rolling_5h", "percent": 16},
                    "tokens": {"input": 100, "output": 50}
                }
            }
        });
        let resp = OpenAiChatCodec.decode_response(&body).expect("decode");
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 50);
        assert_eq!(usage.total_tokens, 150);
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.reasoning_tokens, Some(12));
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0.0012)));
        assert_eq!(
            usage.extra.get("opencode"),
            Some(&body["usage"]["opencode"]),
            "usage.opencode.* preserved verbatim"
        );
        assert_eq!(
            usage.extra.get("prompt_tokens_details"),
            Some(&serde_json::json!({"cached_tokens": 40}))
        );
        assert_eq!(
            usage.extra.get("completion_tokens_details"),
            Some(&serde_json::json!({"reasoning_tokens": 12}))
        );
        assert!(!usage.extra.contains_key("prompt_tokens"));

        // Serialisation round-trips provider extras at the usage top level.
        let serialised = serde_json::to_value(&usage).expect("serialise");
        assert_eq!(serialised["cost"], 0.0012);
        assert_eq!(serialised["opencode"]["billing_source"], "subscription");
        assert_eq!(serialised["cache_read_tokens"], 40);
        assert!(serialised.get("extra").is_none());

        // The OpenAI-compatible codec shares the same decoder.
        let compat = OpenAiCompatibleCodec
            .decode_response(&body)
            .expect("decode compatible");
        assert_eq!(compat.usage.expect("usage").cache_read_tokens, Some(40));
    }

    #[test]
    fn openrouter_style_usage_cost_is_preserved() {
        let body = serde_json::json!({
            "id": "chatcmpl-or-1",
            "model": "openrouter/model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "cost": 0.00042,
                "total_cost_usd": 0.00042
            }
        });
        let resp = OpenAiChatCodec.decode_response(&body).expect("decode");
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0.00042)));
        assert_eq!(
            usage.extra.get("total_cost_usd"),
            Some(&serde_json::json!(0.00042))
        );
    }

    #[test]
    fn anthropic_maps_cache_tokens_and_preserves_extras() {
        let body = serde_json::json!({
            "id": "msg_usage",
            "model": "claude-x",
            "content": [{"type": "text", "text": "hi"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 100,
                "output_tokens": 20,
                "cache_read_input_tokens": 60,
                "cache_creation_input_tokens": 10,
                "service_tier": "standard",
                "cost": 0.003
            }
        });
        let resp = AnthropicMessagesCodec
            .decode_response(&body)
            .expect("decode");
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 20);
        assert_eq!(usage.total_tokens, 120);
        assert_eq!(usage.cache_read_tokens, Some(60));
        assert_eq!(usage.cache_write_tokens, Some(10));
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(
            usage.extra.get("service_tier"),
            Some(&serde_json::json!("standard"))
        );
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0.003)));
        assert!(!usage.extra.contains_key("input_tokens"));
        assert!(!usage.extra.contains_key("cache_read_input_tokens"));
    }

    #[test]
    fn gemini_maps_cached_and_thought_tokens_and_preserves_extras() {
        let body = serde_json::json!({
            "responseId": "r-usage",
            "modelVersion": "gemini-x",
            "candidates": [{"content": {"role": "model", "parts": [{"text": "hi"}]}}],
            "usageMetadata": {
                "promptTokenCount": 80,
                "candidatesTokenCount": 30,
                "totalTokenCount": 110,
                "cachedContentTokenCount": 20,
                "thoughtsTokenCount": 7,
                "toolUsePromptTokenCount": 3
            }
        });
        let resp = GeminiCodec.decode_response(&body).expect("decode");
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 80);
        assert_eq!(usage.completion_tokens, 30);
        assert_eq!(usage.total_tokens, 110);
        assert_eq!(usage.cache_read_tokens, Some(20));
        assert_eq!(usage.reasoning_tokens, Some(7));
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(
            usage.extra.get("toolUsePromptTokenCount"),
            Some(&serde_json::json!(3))
        );
        assert!(!usage.extra.contains_key("cachedContentTokenCount"));
        assert!(!usage.extra.contains_key("thoughtsTokenCount"));
    }

    #[test]
    fn openai_responses_maps_usage_details_and_preserves_extras() {
        let body = serde_json::json!({
            "id": "resp_usage",
            "model": "gpt-x",
            "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": "hi"}
            ]}],
            "usage": {
                "input_tokens": 40,
                "output_tokens": 15,
                "total_tokens": 55,
                "input_tokens_details": {"cached_tokens": 10},
                "output_tokens_details": {"reasoning_tokens": 5},
                "cost": 0.0007
            }
        });
        let resp = OpenAiResponsesCodec.decode_response(&body).expect("decode");
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 40);
        assert_eq!(usage.completion_tokens, 15);
        assert_eq!(usage.total_tokens, 55);
        assert_eq!(usage.cache_read_tokens, Some(10));
        assert_eq!(usage.reasoning_tokens, Some(5));
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0.0007)));
        assert_eq!(
            usage.extra.get("input_tokens_details"),
            Some(&serde_json::json!({"cached_tokens": 10}))
        );
        assert_eq!(
            usage.extra.get("output_tokens_details"),
            Some(&serde_json::json!({"reasoning_tokens": 5}))
        );
        assert!(!usage.extra.contains_key("input_tokens"));
    }

    // --- factory + errors ---

    #[test]
    fn codec_for_dispatches_known_and_unknown_protocols() {
        for proto in ProtocolId::all() {
            let codec = codec_for(&proto).unwrap_or_else(|| panic!("missing codec: {proto}"));
            assert_eq!(codec.protocol(), proto);
        }
        assert!(codec_for(&ProtocolId("custom-wire".to_string())).is_none());
    }

    #[test]
    fn decode_reports_malformed_payload_as_error() {
        let err = OpenAiChatCodec
            .decode_response(&serde_json::json!({"choices": "not-an-array"}))
            .unwrap_err();
        assert!(matches!(err, CodecError::Decode { .. }));
    }
}
