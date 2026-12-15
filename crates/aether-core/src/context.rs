use crate::prompt::{estimate_tokens, SYSTEM_PROMPT};
use crate::session::{NodeKind, SessionNode, SessionTree};
use crate::types::{ContentBlock, Message, Role};

#[derive(Debug, Clone)]
pub struct AssembledContext {
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub cache_breakpoint_index: Option<usize>,
    pub prefix_hash: [u8; 32],
    pub estimated_tokens: usize,
    pub prefix_stability_ratio: f64,
}

pub struct ContextAssembler {
    last_hashes: Vec<[u8; 32]>,
    last_applied_epoch: u64,
}

impl Default for ContextAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextAssembler {
    pub fn new() -> Self {
        Self {
            last_hashes: Vec::new(),
            last_applied_epoch: 0,
        }
    }

    pub fn assemble(&mut self, tree: &SessionTree) -> AssembledContext {
        let chain = tree.active_chain();
        let current_epoch = tree.compact_epoch();
        let apply_masks = current_epoch > self.last_applied_epoch;
        if apply_masks {
            self.last_applied_epoch = current_epoch;
        }

        let mut messages = Vec::new();
        let mut active_hashes = Vec::new();

        for node in &chain {
            active_hashes.push(node.prefix_hash);
            if let Some(msg) = node_to_message(node, apply_masks || self.last_applied_epoch > 0) {
                messages.push(msg);
            }
        }

        let shared_prefix = self
            .last_hashes
            .iter()
            .zip(active_hashes.iter())
            .take_while(|(a, b)| a == b)
            .count();

        let stability = if active_hashes.is_empty() {
            1.0
        } else {
            shared_prefix as f64 / active_hashes.len() as f64
        };
        self.last_hashes = active_hashes;

        let cache_breakpoint_index = messages.len().checked_sub(1);

        let prefix_hash = chain
            .last()
            .map(|n| n.prefix_hash)
            .unwrap_or([0u8; 32]);

        let mut estimated_tokens = estimate_tokens(SYSTEM_PROMPT);
        for m in &messages {
            for b in &m.blocks {
                match b {
                    ContentBlock::Media { .. } => estimated_tokens += 1000,
                    _ => {
                        let serialized = serde_json::to_string(b).unwrap_or_default();
                        estimated_tokens += estimate_tokens(&serialized);
                    }
                }
            }
        }

        AssembledContext {
            system_prompt: SYSTEM_PROMPT.to_string(),
            messages,
            cache_breakpoint_index,
            prefix_hash,
            estimated_tokens,
            prefix_stability_ratio: stability,
        }
    }
}

fn node_to_message(node: &SessionNode, apply_masks: bool) -> Option<Message> {
    match &node.payload {
        NodeKind::Message { message } => {
            if apply_masks && node.masked && message.role == Role::Tool {
                let masked_blocks = message
                    .blocks
                    .iter()
                    .map(|b| match b {
                        ContentBlock::ToolResult(r) => ContentBlock::ToolResult(crate::types::ToolResult {
                            tool_call_id: r.tool_call_id.clone(),
                            name: r.name.clone(),
                            output: format!("[masked stale output ({} bytes)]", r.output.len()),
                            is_error: r.is_error,
                        }),
                        other => other.clone(),
                    })
                    .collect();
                Some(Message {
                    role: message.role,
                    blocks: masked_blocks,
                })
            } else {
                Some(message.clone())
            }
        }
        NodeKind::Checkpoint { .. } => None,
        NodeKind::RewindNote { from_head, note } => Some(Message::user_text(format!(
            "[context branch resumed from ancestor; discarded branch {from_head}: {note}]"
        ))),
    }
}
