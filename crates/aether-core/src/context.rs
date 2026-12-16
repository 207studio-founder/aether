use crate::prompt::{estimate_tokens, SYSTEM_PROMPT};
use crate::session::{NodeId, NodeKind, SessionError, SessionNode, SessionTree};
use crate::task_state::TaskState;
use crate::types::{ContentBlock, Message, Role};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionPolicy {
    pub high_water_tokens: usize,
    pub pre_compact_tokens: usize,
    pub keep_recent_messages: usize,
    pub min_turns_between_compactions: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            high_water_tokens: 160_000,
            pre_compact_tokens: 120_000,
            keep_recent_messages: 16,
            min_turns_between_compactions: 4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompactionResult {
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub compacted_count: usize,
    pub covered_until: NodeId,
    pub summary_node_id: NodeId,
}

#[derive(Debug, Clone)]
pub struct AssembledContext {
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub cache_anchor_index: Option<usize>,
    pub cache_breakpoint_index: Option<usize>,
    pub prefix_hash: [u8; 32],
    pub wire_prefix_hash: [u8; 32],
    pub compact_epoch: u64,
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
        self.assemble_with_system(tree, SYSTEM_PROMPT)
    }

    pub fn assemble_with_system(
        &mut self,
        tree: &SessionTree,
        system_prompt: &str,
    ) -> AssembledContext {
        let chain = tree.active_chain();
        let current_epoch = tree.compact_epoch();
        let apply_masks = current_epoch > self.last_applied_epoch;
        if apply_masks {
            self.last_applied_epoch = current_epoch;
        }
        let mask_active = apply_masks || self.last_applied_epoch > 0;

        let mut messages = Vec::new();
        let mut cache_anchor_index = None;

        if let Some((comp_idx, comp_node, keep_from)) = tree.active_compaction_boundary() {
            if let NodeKind::CompactionSummary { summary, .. } = &comp_node.payload {
                cache_anchor_index = Some(0);
                messages.push(Message::user_text(summary.clone()));
            }
            let start_idx = keep_from
                .and_then(|kid| chain[..comp_idx].iter().position(|n| n.id == kid))
                .unwrap_or(comp_idx);
            for node in &chain[start_idx..comp_idx] {
                if !matches!(node.payload, NodeKind::CompactionSummary { .. }) {
                    if let Some(msg) = node_to_message(node, mask_active) {
                        messages.push(msg);
                    }
                }
            }
            for node in &chain[(comp_idx + 1)..] {
                if !matches!(node.payload, NodeKind::CompactionSummary { .. }) {
                    if let Some(msg) = node_to_message(node, mask_active) {
                        messages.push(msg);
                    }
                }
            }
        } else {
            for node in &chain {
                if let Some(msg) = node_to_message(node, mask_active) {
                    messages.push(msg);
                }
            }
        }
        sanitize_tool_pairs(&mut messages);

        let mut emitted_hashes = Vec::with_capacity(messages.len());
        let mut prev_wire_hash = [0u8; 32];
        let mut estimated_tokens = estimate_tokens(system_prompt);
        for m in &messages {
            prev_wire_hash = hash_emitted_message(prev_wire_hash, m);
            emitted_hashes.push(prev_wire_hash);
            estimated_tokens = estimated_tokens.saturating_add(m.estimated_tokens());
        }

        let shared_prefix = self
            .last_hashes
            .iter()
            .zip(emitted_hashes.iter())
            .take_while(|(a, b)| a == b)
            .count();

        let stability = if emitted_hashes.is_empty() {
            1.0
        } else {
            shared_prefix as f64 / emitted_hashes.len() as f64
        };
        self.last_hashes = emitted_hashes;

        let cache_breakpoint_index = messages.len().checked_sub(1);

        let prefix_hash = chain
            .last()
            .map(|n| n.prefix_hash)
            .unwrap_or([0u8; 32]);

        AssembledContext {
            system_prompt: system_prompt.to_string(),
            messages,
            cache_anchor_index,
            cache_breakpoint_index,
            prefix_hash,
            wire_prefix_hash: prev_wire_hash,
            compact_epoch: current_epoch,
            estimated_tokens,
            prefix_stability_ratio: stability,
        }
    }
}

fn hash_emitted_message(prev: [u8; 32], msg: &Message) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&prev);
    let role_byte = match msg.role {
        Role::System => 0u8,
        Role::User => 1u8,
        Role::Assistant => 2u8,
        Role::Tool => 3u8,
    };
    hasher.update(&[role_byte]);
    for block in &msg.blocks {
        match block {
            ContentBlock::Text { text } => {
                hasher.update(b"T");
                hasher.update(&(text.len() as u64).to_le_bytes());
                hasher.update(text.as_bytes());
            }
            ContentBlock::ToolUse(tc) => {
                hasher.update(b"U");
                hasher.update(tc.id.as_bytes());
                hasher.update(b"\0");
                hasher.update(tc.name.as_bytes());
                hasher.update(b"\0");
                let args = tc.arguments.to_string();
                hasher.update(args.as_bytes());
            }
            ContentBlock::ToolResult(tr) => {
                hasher.update(b"R");
                hasher.update(tr.tool_call_id.as_bytes());
                hasher.update(b"\0");
                hasher.update(&[u8::from(tr.is_error)]);
                hasher.update(&(tr.output.len() as u64).to_le_bytes());
                hasher.update(tr.output.as_bytes());
            }
            ContentBlock::Media {
                mime_type,
                data_base64,
            } => {
                hasher.update(b"M");
                hasher.update(mime_type.as_bytes());
                hasher.update(b"\0");
                hasher.update(&(data_base64.len() as u64).to_le_bytes());
                hasher.update(data_base64.as_bytes());
            }
            ContentBlock::Reasoning(r) => {
                hasher.update(b"E");
                if let Some(id) = &r.id {
                    hasher.update(id.as_bytes());
                }
                hasher.update(b"\0");
                if let Some(enc) = &r.encrypted_content {
                    hasher.update(&(enc.len() as u64).to_le_bytes());
                    hasher.update(enc.as_bytes());
                }
                hasher.update(b"\0");
                if let Some(model) = &r.model {
                    hasher.update(model.as_bytes());
                }
                hasher.update(b"\0");
                if let Ok(sum_json) = serde_json::to_string(&r.summary) {
                    hasher.update(sum_json.as_bytes());
                }
            }
        }
    }
    *hasher.finalize().as_bytes()
}

fn sanitize_tool_pairs(messages: &mut Vec<Message>) {
    let mut sanitized = Vec::with_capacity(messages.len());
    let mut i = 0usize;
    while i < messages.len() {
        let msg = messages[i].clone();
        if msg.role == Role::Assistant {
            let uses: Vec<(String, String)> = msg
                .blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse(tc) => Some((tc.id.clone(), tc.name.clone())),
                    _ => None,
                })
                .collect();
            sanitized.push(msg);
            if !uses.is_empty() {
                if i + 1 < messages.len() && messages[i + 1].role == Role::Tool {
                    let mut tool_msg = messages[i + 1].clone();
                    for (id, name) in uses {
                        let present = tool_msg.blocks.iter().any(|b| {
                            matches!(b, ContentBlock::ToolResult(tr) if tr.tool_call_id == id)
                        });
                        if !present {
                            tool_msg.blocks.push(ContentBlock::ToolResult(
                                crate::types::ToolResult {
                                    tool_call_id: id,
                                    name,
                                    output: "tool execution interrupted prior to result".into(),
                                    is_error: true,
                                },
                            ));
                        }
                    }
                    sanitized.push(tool_msg);
                    i += 2;
                    continue;
                } else {
                    let results = uses
                        .into_iter()
                        .map(|(id, name)| crate::types::ToolResult {
                            tool_call_id: id,
                            name,
                            output: "tool execution interrupted prior to result".into(),
                            is_error: true,
                        })
                        .collect();
                    sanitized.push(Message::tool_results(results));
                }
            }
        } else {
            sanitized.push(msg);
        }
        i += 1;
    }
    *messages = sanitized;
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
        NodeKind::Checkpoint { .. } | NodeKind::CompactionSummary { .. } => None,
        NodeKind::RewindNote { from_head, note } => Some(Message::user_text(format!(
            "[context branch resumed from ancestor; discarded branch {from_head}: {note}]"
        ))),
    }
}

pub fn auto_compact_conversation(
    tree: &mut SessionTree,
    system_prompt: &str,
    task_state: Option<&TaskState>,
    token_threshold: usize,
    keep_recent_messages: usize,
) -> Result<Option<CompactionResult>, SessionError> {
    if token_threshold == 0 {
        return Ok(None);
    }
    let before_tokens = ContextAssembler::new()
        .assemble_with_system(tree, system_prompt)
        .estimated_tokens;
    if before_tokens <= token_threshold {
        return Ok(None);
    }
    let fallback_state;
    let state = match task_state {
        Some(ts) => ts,
        None => {
            fallback_state = TaskState::new("auto-compact", "session");
            &fallback_state
        }
    };
    let Some(snapshot) = tree.prepare_compaction_snapshot(keep_recent_messages, state) else {
        return Ok(None);
    };
    let covered_until = snapshot.anchor_head_id.clone();
    let prepared = crate::session::build_prepared_compaction(snapshot);
    let Some(report) = tree.commit_prepared_compaction(prepared, state.active_conflicts.len())?
    else {
        return Ok(None);
    };
    let after_tokens = ContextAssembler::new()
        .assemble_with_system(tree, system_prompt)
        .estimated_tokens;

    Ok(Some(CompactionResult {
        before_tokens,
        after_tokens,
        compacted_count: report.dropped_nodes,
        covered_until,
        summary_node_id: report.summary_node_id,
    }))
}
