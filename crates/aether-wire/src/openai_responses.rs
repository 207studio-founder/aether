use crate::error::WireError;
use crate::openai_chat::{CompletionRequest, StreamEvent};
use crate::sse::SseFrame;
use aether_core::{ContentBlock, ReasoningBlock, Role, ToolCall, Usage};
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn build_body(req: &CompletionRequest) -> Value {
    let mut input = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::System => {}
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
                                parts.push(json!({ "type": "input_text", "text": text }));
                            }
                            ContentBlock::Media {
                                mime_type,
                                data_base64,
                            } => {
                                parts.push(json!({
                                    "type": "input_image",
                                    "image_url": format!("data:{mime_type};base64,{data_base64}")
                                }));
                            }
                            _ => {}
                        }
                    }
                    input.push(json!({
                        "role": "user",
                        "content": parts
                    }));
                } else {
                    input.push(json!({
                        "role": "user",
                        "content": m.text_content()
                    }));
                }
            }
            Role::Assistant => {
                for (idx, b) in m.blocks.iter().enumerate() {
                    match b {
                        ContentBlock::Reasoning(r) => {
                            let enc = r.encrypted_content.as_deref().filter(|s| !s.is_empty());
                            let model_ok =
                                r.model.as_deref().is_none_or(|model| model == req.model);
                            let has_following = m.blocks[(idx + 1)..].iter().any(|next| match next {
                                ContentBlock::Text { text } => !text.is_empty(),
                                ContentBlock::ToolUse(_) => true,
                                _ => false,
                            });
                            if let Some(encrypted_content) = enc {
                                if model_ok && has_following {
                                    let mut obj = json!({
                                        "type": "reasoning",
                                        "summary": r.summary,
                                        "encrypted_content": encrypted_content,
                                    });
                                    if let Some(id) = r.id.as_deref().filter(|s| !s.is_empty()) {
                                        obj["id"] = Value::String(id.to_string());
                                    }
                                    input.push(obj);
                                }
                            }
                        }
                        ContentBlock::Text { text } if !text.is_empty() => {
                            input.push(json!({
                                "role": "assistant",
                                "content": text
                            }));
                        }
                        ContentBlock::ToolUse(tc) => {
                            input.push(json!({
                                "type": "function_call",
                                "call_id": tc.id,
                                "name": tc.name,
                                "arguments": tc.arguments.to_string(),
                            }));
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => {
                for b in &m.blocks {
                    if let ContentBlock::ToolResult(tr) = b {
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": tr.tool_call_id,
                            "output": tr.output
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
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters
            })
        })
        .collect();

    let mut body = json!({
        "model": req.model,
        "instructions": req.system_prompt,
        "input": input,
        "stream": true,
        "store": false
    });
    if !tools.is_empty() || req.reasoning_effort.is_some() {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if let Some(max_tokens) = req.max_tokens {
        body["max_output_tokens"] = json!(max_tokens);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    if let Some(effort) = &req.reasoning_effort {
        body["reasoning"] = json!({ "effort": effort });
    }
    if let Some(key) = &req.prompt_cache_key {
        body["prompt_cache_key"] = Value::String(key.clone());
    }
    if let Some(tier) = &req.service_tier {
        body["service_tier"] = Value::String(tier.clone());
    }
    body
}

#[derive(Default)]
struct PendingFn {
    call_id: String,
    name: String,
    args: String,
}

#[derive(Default)]
pub struct OpenAiResponsesStream {
    items: HashMap<String, PendingFn>,
    saw_reasoning_item: bool,
    done_emitted: bool,
}

impl OpenAiResponsesStream {
    pub fn decode(&mut self, frame: &SseFrame) -> Result<Vec<StreamEvent>, WireError> {
        let mut events = Vec::new();
        if frame.data.trim() == "[DONE]" {
            if !self.done_emitted {
                self.done_emitted = true;
                events.push(StreamEvent::Done);
            }
            return Ok(events);
        }

        let v: Value = serde_json::from_str(&frame.data)?;
        let kind = frame
            .event
            .as_deref()
            .or_else(|| v.get("type").and_then(Value::as_str))
            .unwrap_or_default();

        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        events.push(StreamEvent::TextDelta(delta.to_string()));
                    }
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or(&item_id)
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        self.items.insert(
                            item_id,
                            PendingFn {
                                call_id,
                                name,
                                args: String::new(),
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = v.get("item_id").and_then(Value::as_str).unwrap_or_default();
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or_default();
                if let Some(entry) = self.items.get_mut(item_id) {
                    entry.args.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = v.get("item_id").and_then(Value::as_str).unwrap_or_default();
                if let Some(mut entry) = self.items.remove(item_id) {
                    if let Some(full) = v.get("arguments").and_then(Value::as_str) {
                        if entry.args.is_empty() {
                            entry.args = full.to_string();
                        }
                    }
                    let arguments = match serde_json::from_str::<Value>(&entry.args) {
                        Ok(v) => v,
                        Err(_) => Value::String(entry.args),
                    };
                    events.push(StreamEvent::ToolCall(ToolCall {
                        id: entry.call_id,
                        name: entry.name,
                        arguments,
                    }));
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call") => {
                            let item_id =
                                item.get("id").and_then(Value::as_str).unwrap_or_default();
                            if let Some(mut entry) = self.items.remove(item_id) {
                                if entry.args.is_empty() {
                                    if let Some(full) =
                                        item.get("arguments").and_then(Value::as_str)
                                    {
                                        entry.args = full.to_string();
                                    }
                                }
                                let arguments = match serde_json::from_str::<Value>(&entry.args) {
                                    Ok(v) => v,
                                    Err(_) => Value::String(entry.args),
                                };
                                events.push(StreamEvent::ToolCall(ToolCall {
                                    id: entry.call_id,
                                    name: entry.name,
                                    arguments,
                                }));
                            }
                        }
                        Some("reasoning") => {
                            if let Some(r) = decode_reasoning_item(item) {
                                self.saw_reasoning_item = true;
                                events.push(StreamEvent::Reasoning(r));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if kind == "response.incomplete" {
                    self.items.clear();
                }
                if !self.saw_reasoning_item {
                    if let Some(output) = v
                        .get("response")
                        .and_then(|r| r.get("output"))
                        .and_then(Value::as_array)
                    {
                        for item in output {
                            if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                                if let Some(r) = decode_reasoning_item(item) {
                                    self.saw_reasoning_item = true;
                                    events.push(StreamEvent::Reasoning(r));
                                }
                            }
                        }
                    }
                }
                if let Some(usage) = v.get("response").and_then(|r| r.get("usage")) {
                    let input_tok = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tok = usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cached = usage
                        .get("input_tokens_details")
                        .and_then(|d| d.get("cached_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    events.push(StreamEvent::Usage(Usage {
                        input_tokens: input_tok.saturating_sub(cached),
                        output_tokens: output_tok,
                        cache_read_tokens: cached,
                        cache_write_tokens: 0,
                    }));
                }
                if !self.done_emitted {
                    self.done_emitted = true;
                    events.push(StreamEvent::Done);
                }
            }
            "response.failed" | "error" => {
                return Err(WireError::ApiStatus {
                    status: classify_sse_error_status(&v),
                    body: frame.data.clone(),
                });
            }
            _ => {}
        }
        Ok(events)
    }

    pub fn is_complete(&self) -> bool {
        self.done_emitted && self.items.is_empty()
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        Vec::new()
    }
}

fn decode_reasoning_item(item: &Value) -> Option<ReasoningBlock> {
    let encrypted_content = item
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)?;
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let summary = item
        .get("summary")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some(ReasoningBlock {
        id,
        encrypted_content: Some(encrypted_content),
        summary,
        model: None,
    })
}

fn classify_sse_error_status(v: &Value) -> u16 {
    let err = v
        .get("error")
        .or_else(|| v.pointer("/response/error"))
        .unwrap_or(v);
    let err_type = err
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let err_code = err
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if err_type.contains("service_unavailable")
        || err_type.contains("overloaded")
        || err_code.contains("overloaded")
        || err_code.contains("unavailable")
    {
        503
    } else if err_type.contains("rate_limit") || err_code.contains("rate_limit") {
        429
    } else if err_type.contains("server_error")
        || err_code.contains("server_error")
        || err_code.contains("internal_error")
    {
        500
    } else {
        400
    }
}
