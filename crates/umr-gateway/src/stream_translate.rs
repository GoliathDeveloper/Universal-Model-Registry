//! Server-side SSE translation from non-OpenAI upstream streaming protocols
//! (`anthropic-messages`, `gemini`, `openai-responses`) into OpenAI
//! `chat.completion.chunk` SSE events for `/v1/chat/completions` streaming
//! clients.
//!
//! The translator is incremental: upstream SSE lines are parsed as they arrive
//! and mapped into zero or more OpenAI-format `data: {...}\n\n` chunks. A
//! final `data: [DONE]\n\n` sentinel is emitted once the upstream stream ends.
//! When the upstream reports token usage, an OpenAI-style usage chunk
//! (`choices: []`, `usage: {prompt_tokens, completion_tokens, total_tokens}`)
//! is emitted before `[DONE]` so the existing usage-tracking reader can count
//! the stream.

use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use umr_core::protocol::ProtocolId;

static STREAM_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Which upstream wire protocol the SSE bytes speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamProtocol {
    Anthropic,
    Gemini,
    OpenAiResponses,
}

impl StreamProtocol {
    /// Map a UMR protocol id to a supported streaming translation target.
    pub fn from_protocol_id(id: &ProtocolId) -> Option<Self> {
        if id == &ProtocolId::anthropic_messages() {
            Some(Self::Anthropic)
        } else if id == &ProtocolId::gemini() {
            Some(Self::Gemini)
        } else if id == &ProtocolId::openai_responses() {
            Some(Self::OpenAiResponses)
        } else {
            None
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_completion_id() -> String {
    let n = STREAM_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("chatcmpl-umr-{}-{n}", now_unix())
}

/// Incremental translator: feed one SSE `data:` payload (plus the optional
/// preceding `event:` name) and receive zero or more OpenAI SSE chunk strings
/// (each `data: {...}\n\n`).
pub struct StreamTranslator {
    protocol: StreamProtocol,
    id: String,
    created: u64,
    model: String,
    started_with_role: bool,
    /// Upstream tool slot bookkeeping (`block:0`, `item:fc_1`, `idx:1`, ...) →
    /// OpenAI `tool_calls[].index`.
    tool_slots: HashMap<String, usize>,
    next_tool_index: usize,
    finish_reason: Option<String>,
    usage: Option<(u64, u64)>,
    error: Option<String>,
}

impl StreamTranslator {
    /// Create a translator for `protocol`; `model` is echoed in emitted chunks.
    pub fn new(protocol: StreamProtocol, model: impl Into<String>) -> Self {
        Self {
            protocol,
            id: default_completion_id(),
            created: now_unix(),
            model: model.into(),
            started_with_role: false,
            tool_slots: HashMap::new(),
            next_tool_index: 0,
            finish_reason: None,
            usage: None,
            error: None,
        }
    }

    /// Handle one upstream SSE event. `event` is the preceding `event:` line
    /// (if any); `data` is the payload after `data:`.
    pub fn handle_event(&mut self, event: Option<&str>, data: &str) -> Vec<String> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Vec::new();
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        match self.protocol {
            StreamProtocol::Anthropic => self.handle_anthropic(event, &value),
            StreamProtocol::Gemini => self.handle_gemini(&value),
            StreamProtocol::OpenAiResponses => self.handle_responses(&value),
        }
    }

    /// Flush the terminating chunk(s): finish chunk, optional usage chunk and
    /// the `[DONE]` sentinel.
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if let Some(err) = self.error.take() {
            let payload = json!({
                "error": {"message": err, "type": "upstream_error"}
            });
            out.push_str(&format!("data: {payload}\n\n"));
        }
        if !self.started_with_role {
            self.started_with_role = true;
            out.push_str(&self.chunk(json!({"role": "assistant"}), None));
        }
        let reason = self
            .finish_reason
            .clone()
            .unwrap_or_else(|| "stop".to_string());
        out.push_str(&self.chunk(json!({}), Some(&reason)));
        if let Some((prompt, completion)) = self.usage {
            let usage_chunk = json!({
                "id": self.id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt,
                    "completion_tokens": completion,
                    "total_tokens": prompt + completion,
                }
            });
            out.push_str(&format!("data: {usage_chunk}\n\n"));
        }
        out.push_str("data: [DONE]\n\n");
        out
    }

    fn chunk(&self, delta: Value, finish_reason: Option<&str>) -> String {
        let payload = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
            }],
        });
        format!("data: {payload}\n\n")
    }

    fn role_chunk(&mut self) -> String {
        if self.started_with_role {
            return String::new();
        }
        self.started_with_role = true;
        self.chunk(json!({"role": "assistant", "content": ""}), None)
    }

    fn content_chunk(&mut self, text: &str) -> String {
        let mut out = self.role_chunk();
        if !text.is_empty() {
            out.push_str(&self.chunk(json!({"content": text}), None));
        }
        out
    }

    fn tool_slot(&mut self, key: String) -> usize {
        if let Some(idx) = self.tool_slots.get(&key) {
            return *idx;
        }
        let idx = self.next_tool_index;
        self.next_tool_index += 1;
        self.tool_slots.insert(key, idx);
        idx
    }

    fn set_usage(&mut self, prompt: u64, completion: u64) {
        let entry = self.usage.unwrap_or((0, 0));
        self.usage = Some((entry.0.max(prompt), entry.1.max(completion)));
    }

    fn map_finish_reason(&mut self, raw: &str) {
        let mapped = match raw {
            "end_turn" | "stop" | "stop_sequence" | "STOP" => "stop",
            "max_tokens" | "MAX_TOKENS" | "length" => "length",
            "tool_use" | "tool_calls" | "function_call" => "tool_calls",
            "refusal" | "content_filter" | "SAFETY" | "RECITATION" | "BLOCKLIST"
            | "PROHIBITED_CONTENT" => "content_filter",
            _ => "stop",
        };
        self.finish_reason = Some(mapped.to_string());
    }

    // --- Anthropic Messages -------------------------------------------------

    fn handle_anthropic(&mut self, event: Option<&str>, value: &Value) -> Vec<String> {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event)
            .unwrap_or("");
        let mut out = String::new();
        match kind {
            "message_start" => {
                if let Some(msg) = value.get("message") {
                    if let Some(id) = msg.get("id").and_then(Value::as_str) {
                        self.id = id.to_string();
                    }
                    if let Some(usage) = msg.get("usage") {
                        let input = usage
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let output = usage
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        self.set_usage(input, output);
                    }
                }
                out.push_str(&self.role_chunk());
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = value.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let slot = self.tool_slot(format!("block:{index}"));
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("call_0");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            out.push_str(&self.role_chunk());
                            out.push_str(&self.chunk(
                                json!({
                                    "tool_calls": [{
                                        "index": slot,
                                        "id": id,
                                        "type": "function",
                                        "function": {"name": name, "arguments": ""}
                                    }]
                                }),
                                None,
                            ));
                        }
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                out.push_str(&self.content_chunk(text));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(delta) = value.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                out.push_str(&self.content_chunk(text));
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            {
                                let slot = self.tool_slot(format!("block:{index}"));
                                out.push_str(&self.chunk(
                                    json!({
                                        "tool_calls": [{
                                            "index": slot,
                                            "function": {"arguments": partial}
                                        }]
                                    }),
                                    None,
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.map_finish_reason(reason);
                }
                if let Some(usage) = value.get("usage") {
                    let input = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let output = usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.set_usage(input, output);
                }
            }
            "error" => {
                let message = value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("anthropic stream error");
                self.error = Some(message.to_string());
            }
            _ => {}
        }
        if out.is_empty() {
            Vec::new()
        } else {
            vec![out]
        }
    }

    // --- Gemini -------------------------------------------------------------

    fn handle_gemini(&mut self, value: &Value) -> Vec<String> {
        let mut out = String::new();
        if let Some(usage) = value.get("usageMetadata") {
            let prompt = usage
                .get("promptTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let completion = usage
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.set_usage(prompt, completion);
        }
        if let Some(feedback) = value.get("promptFeedback") {
            if let Some(reason) = feedback.get("blockReason").and_then(Value::as_str) {
                self.finish_reason = Some("content_filter".to_string());
                self.error = Some(format!("gemini blocked the prompt: {reason}"));
            }
        }
        if let Some(candidates) = value.get("candidates").and_then(Value::as_array) {
            for candidate in candidates {
                if let Some(parts) = candidate
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if part.get("thought").and_then(Value::as_bool) == Some(true) {
                            continue;
                        }
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push_str(&self.content_chunk(text));
                        }
                        if let Some(call) = part.get("functionCall") {
                            // Each functionCall part is a complete call; allocate
                            // a fresh slot for it.
                            let slot = self.next_tool_index;
                            self.next_tool_index += 1;
                            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                            let args = call
                                .get("args")
                                .map(|a| a.to_string())
                                .unwrap_or_else(|| "{}".to_string());
                            out.push_str(&self.role_chunk());
                            out.push_str(&self.chunk(
                                json!({
                                    "tool_calls": [{
                                        "index": slot,
                                        "id": format!("call_{slot}"),
                                        "type": "function",
                                        "function": {"name": name, "arguments": args}
                                    }]
                                }),
                                None,
                            ));
                            self.finish_reason = Some("tool_calls".to_string());
                        }
                    }
                }
                if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                    self.map_finish_reason(reason);
                }
            }
        }
        if out.is_empty() {
            Vec::new()
        } else {
            vec![out]
        }
    }

    // --- OpenAI Responses ---------------------------------------------------

    fn handle_responses(&mut self, value: &Value) -> Vec<String> {
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let mut out = String::new();
        match kind {
            "response.created" | "response.in_progress" => {
                if let Some(resp) = value.get("response") {
                    if let Some(id) = resp.get("id").and_then(Value::as_str) {
                        self.id = id.to_string();
                    }
                }
                out.push_str(&self.role_chunk());
            }
            "response.output_item.added" => {
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(item) = value.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let key = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| format!("item:{id}"))
                            .unwrap_or_else(|| format!("idx:{output_index}"));
                        let slot = self.tool_slot(key);
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            self.tool_slots.insert(id.to_string(), slot);
                        }
                        self.tool_slots.insert(format!("idx:{output_index}"), slot);
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("call_0");
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        out.push_str(&self.role_chunk());
                        out.push_str(&self.chunk(
                            json!({
                                "tool_calls": [{
                                    "index": slot,
                                    "id": call_id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": ""}
                                }]
                            }),
                            None,
                        ));
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    out.push_str(&self.content_chunk(delta));
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    let slot = value
                        .get("item_id")
                        .and_then(Value::as_str)
                        .and_then(|id| self.tool_slots.get(id).copied())
                        .or_else(|| {
                            value
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .and_then(|idx| self.tool_slots.get(&format!("idx:{idx}")).copied())
                        })
                        .unwrap_or(0);
                    out.push_str(&self.chunk(
                        json!({
                            "tool_calls": [{
                                "index": slot,
                                "function": {"arguments": delta}
                            }]
                        }),
                        None,
                    ));
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        self.finish_reason = Some("tool_calls".to_string());
                    }
                }
            }
            "response.completed" => {
                if let Some(resp) = value.get("response") {
                    if let Some(usage) = resp.get("usage") {
                        let prompt = usage
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let completion = usage
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        self.set_usage(prompt, completion);
                    }
                    let has_tool = resp
                        .get("output")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items.iter().any(|i| {
                                i.get("type").and_then(Value::as_str) == Some("function_call")
                            })
                        })
                        .unwrap_or(false);
                    if has_tool {
                        self.finish_reason = Some("tool_calls".to_string());
                    }
                    if resp.get("status").and_then(Value::as_str) == Some("incomplete")
                        && resp
                            .get("incomplete_details")
                            .and_then(|d| d.get("reason"))
                            .and_then(Value::as_str)
                            == Some("max_output_tokens")
                    {
                        self.finish_reason = Some("length".to_string());
                    }
                }
            }
            "response.failed" | "error" => {
                let message = value
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .and_then(|e| e.get("message"))
                    .or_else(|| value.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("openai responses stream error");
                self.error = Some(message.to_string());
            }
            _ => {}
        }
        if out.is_empty() {
            Vec::new()
        } else {
            vec![out]
        }
    }
}

/// `Read` adapter that wraps an upstream SSE stream and re-emits it as
/// OpenAI-compatible `chat.completion.chunk` SSE events.
pub struct TranslatedStreamReader {
    inner: Box<dyn Read + Send>,
    translator: StreamTranslator,
    pending: Vec<u8>,
    line_buf: Vec<u8>,
    event_name: Option<String>,
    eof: bool,
}

impl TranslatedStreamReader {
    /// Wrap `inner` (upstream SSE bytes) for `protocol`.
    pub fn new(
        inner: Box<dyn Read + Send>,
        protocol: StreamProtocol,
        model: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            translator: StreamTranslator::new(protocol, model),
            pending: Vec::new(),
            line_buf: Vec::new(),
            event_name: None,
            eof: false,
        }
    }

    fn push(&mut self, text: &str) {
        if !text.is_empty() {
            self.pending.extend_from_slice(text.as_bytes());
        }
    }

    fn process_line(&mut self, line: &str) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            self.event_name = None;
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event_name = Some(rest.trim().to_string());
            return;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.trim();
            let event = self.event_name.take();
            let outputs = self.translator.handle_event(event.as_deref(), data);
            for output in outputs {
                self.push(&output);
            }
        }
    }
}

impl Read for TranslatedStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.pending.is_empty() {
                let n = self.pending.len().min(buf.len());
                buf[..n].copy_from_slice(&self.pending[..n]);
                self.pending.drain(..n);
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            let mut chunk = [0u8; 4096];
            match self.inner.read(&mut chunk) {
                Ok(0) => {
                    if !self.line_buf.is_empty() {
                        let raw = std::mem::take(&mut self.line_buf);
                        let line = String::from_utf8_lossy(&raw).to_string();
                        self.process_line(&line);
                    }
                    let tail = self.translator.finish();
                    self.push(&tail);
                    self.eof = true;
                }
                Ok(n) => {
                    self.line_buf.extend_from_slice(&chunk[..n]);
                    while let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
                        let raw: Vec<u8> = self.line_buf.drain(..=pos).collect();
                        let line = String::from_utf8_lossy(&raw);
                        self.process_line(&line);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn collect(mut reader: impl Read) -> String {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn sse_chunks(output: &str) -> Vec<Value> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|payload| *payload != "[DONE]")
            .map(|payload| serde_json::from_str(payload).unwrap())
            .collect()
    }

    #[test]
    fn anthropic_stream_translates_text_and_usage() {
        let upstream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":12}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let reader = TranslatedStreamReader::new(
            Box::new(io::Cursor::new(upstream.as_bytes().to_vec())),
            StreamProtocol::Anthropic,
            "claude-alias",
        );
        let output = collect(reader);
        assert!(output.ends_with("data: [DONE]\n\n"));
        let chunks = sse_chunks(&output);
        let text: String = chunks
            .iter()
            .filter_map(|c| {
                c["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(text, "Hello");
        assert_eq!(chunks[0]["id"], "msg_1");
        assert_eq!(chunks[0]["model"], "claude-alias");
        let finish = chunks
            .iter()
            .find(|c| c["choices"][0]["finish_reason"].is_string())
            .expect("finish chunk");
        assert_eq!(finish["choices"][0]["finish_reason"], "stop");
        let usage = chunks
            .iter()
            .find(|c| c.get("usage").is_some())
            .expect("usage");
        assert_eq!(usage["usage"]["prompt_tokens"], 12);
        assert_eq!(usage["usage"]["completion_tokens"], 7);
        assert_eq!(usage["usage"]["total_tokens"], 19);
    }

    #[test]
    fn anthropic_stream_translates_tool_use() {
        let upstream = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\"}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_9\",\"name\":\"lookup\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"x\\\"}\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        );
        let reader = TranslatedStreamReader::new(
            Box::new(io::Cursor::new(upstream.as_bytes().to_vec())),
            StreamProtocol::Anthropic,
            "claude-alias",
        );
        let chunks = sse_chunks(&collect(reader));
        let tool_chunks: Vec<&Value> = chunks
            .iter()
            .filter(|c| c["choices"][0]["delta"].get("tool_calls").is_some())
            .collect();
        assert_eq!(tool_chunks.len(), 3);
        assert_eq!(
            tool_chunks[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "toolu_9"
        );
        assert_eq!(
            tool_chunks[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
        assert_eq!(
            tool_chunks[2]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "\"x\"}"
        );
        let finish = chunks
            .iter()
            .find(|c| c["choices"][0]["finish_reason"].is_string())
            .unwrap();
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn gemini_stream_translates_text_tool_and_usage() {
        let upstream = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"there\"},{\"functionCall\":{\"name\":\"f\",\"args\":{\"a\":1}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":6}}\n\n",
        );
        let reader = TranslatedStreamReader::new(
            Box::new(io::Cursor::new(upstream.as_bytes().to_vec())),
            StreamProtocol::Gemini,
            "gemini-alias",
        );
        let chunks = sse_chunks(&collect(reader));
        let text: String = chunks
            .iter()
            .filter_map(|c| {
                c["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(text, "Hi there");
        let tool = chunks
            .iter()
            .find(|c| c["choices"][0]["delta"].get("tool_calls").is_some())
            .expect("tool call chunk");
        assert_eq!(
            tool["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert_eq!(
            tool["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        let usage = chunks.iter().find(|c| c.get("usage").is_some()).unwrap();
        assert_eq!(usage["usage"]["total_tokens"], 10);
    }

    #[test]
    fn openai_responses_stream_translates_text_and_tool_call() {
        let upstream = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello\"}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"do_it\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":1,\"delta\":\"{\\\"x\\\":1}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":9,\"output_tokens\":3},\"output\":[{\"type\":\"message\"},{\"type\":\"function_call\"}]}}\n\n",
        );
        let reader = TranslatedStreamReader::new(
            Box::new(io::Cursor::new(upstream.as_bytes().to_vec())),
            StreamProtocol::OpenAiResponses,
            "gpt-alias",
        );
        let chunks = sse_chunks(&collect(reader));
        assert_eq!(chunks[0]["id"], "resp_1");
        assert!(chunks
            .iter()
            .any(|c| { c["choices"][0]["delta"]["content"].as_str() == Some("Hello") }));
        let tool_added = chunks
            .iter()
            .find(|c| c["choices"][0]["delta"].get("tool_calls").is_some())
            .unwrap();
        assert_eq!(
            tool_added["choices"][0]["delta"]["tool_calls"][0]["id"],
            "call_1"
        );
        assert_eq!(
            tool_added["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "do_it"
        );
        let tool_args = chunks
            .iter()
            .filter(|c| c["choices"][0]["delta"].get("tool_calls").is_some())
            .nth(1)
            .unwrap();
        assert_eq!(
            tool_args["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1}"
        );
        let finish = chunks
            .iter()
            .find(|c| c["choices"][0]["finish_reason"].is_string())
            .unwrap();
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
        let usage = chunks.iter().find(|c| c.get("usage").is_some()).unwrap();
        assert_eq!(usage["usage"]["prompt_tokens"], 9);
        assert_eq!(usage["usage"]["completion_tokens"], 3);
    }

    #[test]
    fn stream_translator_handles_split_lines() {
        // Feed upstream SSE one byte at a time through a reader that yields
        // short chunks to exercise line buffering.
        struct OneByte(Cursor<Vec<u8>>);
        impl Read for OneByte {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if buf.is_empty() {
                    return Ok(0);
                }
                self.0.read(&mut buf[..1])
            }
        }
        let upstream = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]}}]}\n\n";
        let reader = TranslatedStreamReader::new(
            Box::new(OneByte(Cursor::new(upstream.as_bytes().to_vec()))),
            StreamProtocol::Gemini,
            "gemini-alias",
        );
        let output = collect(reader);
        let chunks = sse_chunks(&output);
        assert!(chunks
            .iter()
            .any(|c| { c["choices"][0]["delta"]["content"].as_str() == Some("ok") }));
    }
}
