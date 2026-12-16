use crate::prompt::estimate_tokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub name: String,
    pub output: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
    #[serde(default)]
    pub summary: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text { text: String },
    ToolUse(ToolCall),
    ToolResult(ToolResult),
    Media { mime_type: String, data_base64: String },
    Reasoning(ReasoningBlock),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<ContentBlock>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            blocks: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    pub fn user_with_media(text: impl Into<String>, media: Vec<(String, String)>) -> Self {
        let mut blocks = vec![ContentBlock::Text { text: text.into() }];
        for (mime_type, data_base64) in media {
            blocks.push(ContentBlock::Media {
                mime_type,
                data_base64,
            });
        }
        Self {
            role: Role::User,
            blocks,
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            blocks: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    pub fn assistant_blocks(blocks: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            blocks,
        }
    }

    pub fn tool_results(results: Vec<ToolResult>) -> Self {
        Self {
            role: Role::Tool,
            blocks: results.into_iter().map(ContentBlock::ToolResult).collect(),
        }
    }

    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let ContentBlock::Text { text } = block {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }

    pub fn serialized_len(&self) -> usize {
        serde_json::to_string(self).map(|s| s.len()).unwrap_or(0)
    }

    pub fn estimated_tokens(&self) -> usize {
        let mut total = 6usize;
        for block in &self.blocks {
            total = total.saturating_add(block.estimated_tokens());
        }
        total
    }

    pub fn has_tool_use(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse(_)))
    }

    pub fn has_tool_result(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult(_)))
    }

    pub fn tool_use_ids(&self) -> Vec<&str> {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse(tc) => Some(tc.id.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn tool_result_ids(&self) -> Vec<&str> {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult(tr) => Some(tr.tool_call_id.as_str()),
                _ => None,
            })
            .collect()
    }
}

impl ContentBlock {
    pub fn estimated_tokens(&self) -> usize {
        match self {
            ContentBlock::Text { text } => estimate_tokens(text),
            ContentBlock::ToolUse(tc) => estimate_tokens(&tc.name)
                .saturating_add(estimate_json_bytes(&tc.arguments) / 4)
                .saturating_add(16),
            ContentBlock::ToolResult(tr) => estimate_tokens(&tr.output).saturating_add(12),
            ContentBlock::Media { .. } => 1000,
            ContentBlock::Reasoning(r) => {
                let summary_toks: usize = r
                    .summary
                    .iter()
                    .map(|v| estimate_json_bytes(v) / 4)
                    .sum();
                64usize.saturating_add(summary_toks)
            }
        }
    }
}

fn estimate_json_bytes(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(_) => 8,
        Value::String(s) => s.len().saturating_add(2),
        Value::Array(arr) => {
            let mut sum = 2usize;
            for item in arr {
                sum = sum.saturating_add(estimate_json_bytes(item)).saturating_add(1);
            }
            sum
        }
        Value::Object(map) => {
            let mut sum = 2usize;
            for (k, val) in map {
                sum = sum
                    .saturating_add(k.len())
                    .saturating_add(estimate_json_bytes(val))
                    .saturating_add(4);
            }
            sum
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl Usage {
    pub fn add_assign(&mut self, rhs: Usage) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(rhs.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(rhs.cache_write_tokens);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}
