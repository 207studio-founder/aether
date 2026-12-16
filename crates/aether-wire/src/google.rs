use crate::error::WireError;
use crate::openai_chat::{CompletionRequest, StreamEvent};
use crate::sse::SseFrame;
use aether_core::{ContentBlock, Role, ToolCall, Usage};
use serde_json::{json, Value};
use uuid::Uuid;

pub fn build_body(req: &CompletionRequest) -> Value {
    let mut contents = Vec::new();
    for m in &req.messages {
        let role = match m.role {
            Role::User | Role::Tool => "user",
            Role::Assistant => "model",
            Role::System => continue,
        };
        let mut parts = Vec::new();
        for b in &m.blocks {
            match b {
                ContentBlock::Text { text } => parts.push(json!({ "text": text })),
                ContentBlock::ToolUse(tc) => parts.push(json!({
                    "functionCall": {
                        "name": tc.name,
                        "args": tc.arguments
                    }
                })),
                ContentBlock::ToolResult(tr) => parts.push(json!({
                    "functionResponse": {
                        "name": tr.name,
                        "response": { "output": tr.output, "is_error": tr.is_error }
                    }
                })),
                ContentBlock::Media {
                    mime_type,
                    data_base64,
                } => parts.push(json!({
                    "inlineData": {
                        "mimeType": mime_type,
                        "data": data_base64
                    }
                })),
                ContentBlock::Reasoning(_) => {}
            }
        }
        if !parts.is_empty() {
            contents.push(json!({
                "role": role,
                "parts": parts
            }));
        }
    }

    let declarations: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters
            })
        })
        .collect();

    let mut body = json!({
        "systemInstruction": {
            "parts": [{ "text": req.system_prompt }]
        },
        "contents": contents
    });
    if let Some(max_tokens) = req.max_tokens {
        body["generationConfig"] = json!({
            "maxOutputTokens": max_tokens
        });
    }
    if !declarations.is_empty() {
        body["tools"] = json!([{ "functionDeclarations": declarations }]);
    }
    body
}

#[derive(Default)]
pub struct GoogleStream {
    last_usage: Option<Usage>,
    done_emitted: bool,
}

impl GoogleStream {
    pub fn decode(&mut self, frame: &SseFrame) -> Result<Vec<StreamEvent>, WireError> {
        let mut events = Vec::new();
        if frame.data.trim().is_empty() || frame.data.trim() == "[DONE]" {
            return Ok(events);
        }
        let v: Value = serde_json::from_str(&frame.data)?;

        if let Some(u) = v.get("usageMetadata") {
            let prompt = u.get("promptTokenCount").and_then(Value::as_u64).unwrap_or(0);
            let candidates = u
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let thoughts = u
                .get("thoughtsTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = u
                .get("cachedContentTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.last_usage = Some(Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: candidates.saturating_add(thoughts),
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            });
        }

        if let Some(cands) = v.get("candidates").and_then(Value::as_array) {
            for cand in cands {
                if let Some(parts) = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                events.push(StreamEvent::TextDelta(text.to_string()));
                            }
                        }
                        if let Some(fc) = part.get("functionCall") {
                            let name = fc
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            events.push(StreamEvent::ToolCall(ToolCall {
                                id: format!("gcall_{}", &Uuid::new_v4().simple().to_string()[..8]),
                                name,
                                arguments: args,
                            }));
                        }
                    }
                }
                if cand
                    .get("finishReason")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
                {
                    if let Some(u) = self.last_usage.take() {
                        events.push(StreamEvent::Usage(u));
                    }
                    if !self.done_emitted {
                        self.done_emitted = true;
                        events.push(StreamEvent::Done);
                    }
                }
            }
        }
        Ok(events)
    }

    pub fn is_complete(&self) -> bool {
        self.done_emitted
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        Vec::new()
    }
}
