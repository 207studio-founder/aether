use crate::error::WireError;
use crate::sse::SseFrame;
use aether_core::{ContentBlock, Message, ReasoningBlock, Role, ToolCall, ToolSpec, Usage};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub cache_anchor_index: Option<usize>,
    pub cache_breakpoint_index: Option<usize>,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
    pub prompt_cache_key: Option<String>,
    pub service_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
    Reasoning(ReasoningBlock),
    ToolCall(ToolCall),
    Usage(Usage),
    Done,
}

pub fn build_body(req: &CompletionRequest) -> Value {
    let mut msgs = Vec::new();
    if !req.system_prompt.is_empty() {
        msgs.push(json!({
            "role": "system",
            "content": req.system_prompt
        }));
    }

    for m in &req.messages {
        match m.role {
            Role::System => {
                msgs.push(json!({ "role": "system", "content": m.text_content() }));
            }
            Role::User => {
                let has_media = m
                    .blocks
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Media { .. }));
                if has_media {
                    let mut parts = Vec::new();
                    for b in &m.blocks {
                        match b {
                            ContentBlock::Text { text } if !text.is_empty() => {
                                parts.push(json!({ "type": "text", "text": text }));
                            }
                            ContentBlock::Media {
                                mime_type,
                                data_base64,
                            } => {
                                parts.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{mime_type};base64,{data_base64}")
                                    }
                                }));
                            }
                            _ => {}
                        }
                    }
                    msgs.push(json!({ "role": "user", "content": parts }));
                } else {
                    msgs.push(json!({ "role": "user", "content": m.text_content() }));
                }
            }
            Role::Assistant => {
                let text = m.text_content();
                let mut tool_calls = Vec::new();
                for block in &m.blocks {
                    if let ContentBlock::ToolUse(tc) = block {
                        tool_calls.push(json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments.to_string(),
                            }
                        }));
                    }
                }
                let mut obj = json!({ "role": "assistant" });
                if !text.is_empty() {
                    obj["content"] = Value::String(text);
                } else {
                    obj["content"] = Value::Null;
                }
                if !tool_calls.is_empty() {
                    obj["tool_calls"] = Value::Array(tool_calls);
                }
                msgs.push(obj);
            }
            Role::Tool => {
                for block in &m.blocks {
                    if let ContentBlock::ToolResult(tr) = block {
                        msgs.push(json!({
                            "role": "tool",
                            "tool_call_id": tr.tool_call_id,
                            "content": tr.output
                        }));
                    }
                }
            }
        }
    }

    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters
                }
            })
        })
        .collect();

    let mut body = json!({
        "model": req.model,
        "messages": msgs,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max_tokens) = req.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    body
}

#[derive(Default)]
struct PendingTool {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
pub struct OpenAiChatStream {
    tools: BTreeMap<u64, PendingTool>,
    done_emitted: bool,
}

impl OpenAiChatStream {
    pub fn decode(&mut self, frame: &SseFrame) -> Result<Vec<StreamEvent>, WireError> {
        let mut events = Vec::new();
        if frame.data.trim() == "[DONE]" {
            self.flush_tools(&mut events);
            if !self.done_emitted {
                self.done_emitted = true;
                events.push(StreamEvent::Done);
            }
            return Ok(events);
        }

        let v: Value = serde_json::from_str(&frame.data)?;
        if v.get("error").is_some_and(|e| !e.is_null()) && v.get("choices").is_none() {
            return Err(WireError::ApiStatus {
                status: crate::error::classify_sse_error_status(&v),
                body: frame.data.clone(),
            });
        }
        if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
            let prompt = usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
            let completion = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            events.push(StreamEvent::Usage(Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: completion,
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            }));
        }

        if let Some(choices) = v.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    if let Some(text) = delta.get("content").and_then(Value::as_str) {
                        if !text.is_empty() {
                            events.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                            let entry = self.tools.entry(idx).or_default();
                            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                entry.id = id.to_string();
                            }
                            if let Some(f) = tc.get("function") {
                                if let Some(name) = f.get("name").and_then(Value::as_str) {
                                    entry.name.push_str(name);
                                }
                                if let Some(args) = f.get("arguments").and_then(Value::as_str) {
                                    entry.args.push_str(args);
                                }
                            }
                        }
                    }
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    if !reason.is_empty() {
                        self.flush_tools(&mut events);
                    }
                }
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        Vec::new()
    }

    pub fn is_complete(&self) -> bool {
        self.done_emitted && self.tools.is_empty()
    }

    fn flush_tools(&mut self, events: &mut Vec<StreamEvent>) {
        let tools = std::mem::take(&mut self.tools);
        for (idx, t) in tools {
            let id = if t.id.is_empty() {
                format!("call_{}_{}", idx, &uuid::Uuid::new_v4().simple().to_string()[..6])
            } else {
                t.id
            };
            let arguments = match serde_json::from_str::<Value>(&t.args) {
                Ok(v) => v,
                Err(_) => Value::String(t.args),
            };
            events.push(StreamEvent::ToolCall(ToolCall {
                id,
                name: t.name,
                arguments,
            }));
        }
    }
}
