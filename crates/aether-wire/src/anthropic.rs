use crate::error::WireError;
use crate::openai_chat::{CompletionRequest, StreamEvent};
use crate::sse::SseFrame;
use aether_core::{ContentBlock, Role, ToolCall, Usage};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const ANTHROPIC_REQUIRED_DEFAULT_MAX_TOKENS: u32 = 16_384;

pub fn anthropic_default_max_tokens(model: &str) -> u32 {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude-3-5") || lower.contains("claude-3.5") {
        8_192
    } else if lower.contains("claude-3-haiku")
        || lower.contains("claude-3-opus")
        || lower.contains("claude-3-sonnet")
    {
        4_096
    } else {
        ANTHROPIC_REQUIRED_DEFAULT_MAX_TOKENS
    }
}

pub fn build_body(req: &CompletionRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for (idx, m) in req.messages.iter().enumerate() {
        let is_bp = req.cache_anchor_index == Some(idx) || req.cache_breakpoint_index == Some(idx);
        let role = match m.role {
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
            Role::System => continue,
        };
        let mut content_blocks = Vec::new();
        for b in &m.blocks {
            let obj = match b {
                ContentBlock::Text { text } => json!({ "type": "text", "text": text }),
                ContentBlock::ToolUse(tc) => json!({
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": tc.arguments,
                }),
                ContentBlock::ToolResult(tr) => json!({
                    "type": "tool_result",
                    "tool_use_id": tr.tool_call_id,
                    "content": tr.output,
                    "is_error": tr.is_error,
                }),
                ContentBlock::Media { mime_type, data_base64 } => json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime_type,
                        "data": data_base64,
                    }
                }),
                ContentBlock::Reasoning(_) => continue,
            };
            content_blocks.push(obj);
        }
        if content_blocks.is_empty() {
            continue;
        }
        if is_bp {
            if let Some(last) = content_blocks.last_mut() {
                last["cache_control"] = json!({ "type": "ephemeral" });
            }
        }
        let merged = if let Some(prev) = messages.last_mut() {
            if prev.get("role").and_then(Value::as_str) == Some(role) {
                if let Some(prev_arr) = prev.get_mut("content").and_then(Value::as_array_mut) {
                    prev_arr.extend(content_blocks.clone());
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if !merged {
            messages.push(json!({
                "role": role,
                "content": content_blocks
            }));
        }
    }
    if messages
        .first()
        .and_then(|m| m.get("role").and_then(Value::as_str))
        == Some("assistant")
    {
        messages.insert(
            0,
            json!({
                "role": "user",
                "content": [{ "type": "text", "text": "[continue]" }]
            }),
        );
    }

    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters
            })
        })
        .collect();
    if let Some(last_tool) = tools.last_mut() {
        last_tool["cache_control"] = json!({ "type": "ephemeral" });
    }

    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens.unwrap_or_else(|| anthropic_default_max_tokens(&req.model)),
        "stream": true,
        "system": [{
            "type": "text",
            "text": req.system_prompt,
            "cache_control": { "type": "ephemeral" }
        }],
        "messages": messages,
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    body
}

#[derive(Default)]
struct ActiveBlock {
    id: String,
    name: String,
    initial_json: String,
    delta_json: String,
}

#[derive(Default)]
pub struct AnthropicStream {
    blocks: BTreeMap<u64, ActiveBlock>,
    usage: Usage,
    done_emitted: bool,
}

impl AnthropicStream {
    pub fn decode(&mut self, frame: &SseFrame) -> Result<Vec<StreamEvent>, WireError> {
        let mut events = Vec::new();
        if frame.data.trim().is_empty() {
            return Ok(events);
        }
        let v: Value = serde_json::from_str(&frame.data)?;
        let kind = frame
            .event
            .as_deref()
            .or_else(|| v.get("type").and_then(Value::as_str))
            .unwrap_or_default();

        match kind {
            "message_start" => {
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    self.usage.input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.usage.cache_read_tokens = u
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.usage.cache_write_tokens = u
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(cb) = v.get("content_block") {
                    if cb.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let id = cb.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                        let name = cb.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                        let initial = cb
                            .get("input")
                            .filter(|inp| inp.is_object() && !inp.as_object().unwrap().is_empty())
                            .map(|inp| inp.to_string())
                            .unwrap_or_default();
                        self.blocks.insert(
                            idx,
                            ActiveBlock {
                                id,
                                name,
                                initial_json: initial,
                                delta_json: String::new(),
                            },
                        );
                    }
                }
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(delta) = v.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    events.push(StreamEvent::TextDelta(text.to_string()));
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                if let Some(b) = self.blocks.get_mut(&idx) {
                                    b.delta_json.push_str(part);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(b) = self.blocks.remove(&idx) {
                    let raw_json = if !b.delta_json.is_empty() {
                        b.delta_json
                    } else {
                        b.initial_json
                    };
                    let arguments = if raw_json.trim().is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_str::<Value>(&raw_json) {
                            Ok(v) => v,
                            Err(_) => Value::String(raw_json),
                        }
                    };
                    events.push(StreamEvent::ToolCall(ToolCall {
                        id: b.id,
                        name: b.name,
                        arguments,
                    }));
                }
            }
            "message_delta" => {
                if let Some(u) = v.get("usage") {
                    if let Some(out) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.usage.output_tokens = out;
                    }
                }
            }
            "message_stop" => {
                events.push(StreamEvent::Usage(self.usage));
                if !self.done_emitted {
                    self.done_emitted = true;
                    events.push(StreamEvent::Done);
                }
            }
            "error" => {
                return Err(WireError::ApiStatus {
                    status: crate::error::classify_sse_error_status(&v),
                    body: frame.data.clone(),
                });
            }
            _ => {}
        }
        Ok(events)
    }

    pub fn is_complete(&self) -> bool {
        self.done_emitted && self.blocks.is_empty()
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        Vec::new()
    }
}
