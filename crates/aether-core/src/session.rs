use crate::fork::SessionWriteLock;
use crate::task_state::TaskState;
use crate::types::{ContentBlock, Message, Role, ToolCall, ToolResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use uuid::Uuid;

pub type NodeId = String;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("session {session_id} is locked by another writer")]
pub struct SessionLockBusy {
    pub session_id: String,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("target node or label not found: {0}")]
    TargetNotFound(String),
    #[error("invalid session id: {0}")]
    InvalidSessionId(String),
    #[error("{0}")]
    LockBusy(#[from] SessionLockBusy),
}

pub fn validate_session_id(session_id: &str) -> Result<(), SessionError> {
    if session_id.is_empty() || session_id.len() > 64 {
        return Err(SessionError::InvalidSessionId(session_id.to_string()));
    }
    if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(SessionError::InvalidSessionId(session_id.to_string()));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeKind {
    Message { message: Message },
    Checkpoint { label: String },
    RewindNote { from_head: NodeId, note: String },
    CompactionSummary {
        summary: String,
        dropped_nodes: usize,
        compact_epoch: u64,
        summary_hash: [u8; 32],
        #[serde(default)]
        keep_from_node_id: Option<NodeId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionNode {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub timestamp_ms: u64,
    pub payload: NodeKind,
    pub masked: bool,
    pub prefix_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum JournalEntry {
    Node(SessionNode),
    SetHead { head: NodeId },
    Mask { node_id: NodeId, masked: bool },
    CompactEpoch { epoch: u64 },
}

#[derive(Debug, Clone)]
pub struct BranchSummary {
    pub leaf_id: NodeId,
    pub is_active: bool,
    pub depth: usize,
    pub last_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionReport {
    pub compact_epoch: u64,
    pub dropped_nodes: usize,
    pub kept_nodes: usize,
    pub summary_node_id: NodeId,
    pub evicted_media: usize,
    pub evicted_in_memory: usize,
}

#[derive(Debug, Clone)]
pub struct CompactionSnapshot {
    pub anchor_head_id: NodeId,
    pub keep_from_node_id: Option<NodeId>,
    pub dropped_nodes: usize,
    pub dropped_messages: Vec<Message>,
    pub task_state: TaskState,
}

#[derive(Debug, Clone)]
pub struct PreparedCompaction {
    pub anchor_head_id: NodeId,
    pub keep_from_node_id: Option<NodeId>,
    pub dropped_nodes: usize,
    pub summary: String,
    pub task_state_rev: u64,
    pub conflict_count: usize,
}

pub struct SessionTree {
    id: String,
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    nodes: HashMap<NodeId, SessionNode>,
    order: Vec<NodeId>,
    children: HashMap<NodeId, Vec<NodeId>>,
    labels: HashMap<String, NodeId>,
    head: Option<NodeId>,
    compact_epoch: u64,
}

impl SessionTree {
    pub fn open_or_create(sessions_dir: impl AsRef<Path>, session_id: &str) -> Result<Self, SessionError> {
        validate_session_id(session_id)?;
        let dir = sessions_dir.as_ref();
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{session_id}.jsonl"));
        let mut tree = Self {
            id: session_id.to_string(),
            path: path.clone(),
            writer: None,
            nodes: HashMap::new(),
            order: Vec::new(),
            children: HashMap::new(),
            labels: HashMap::new(),
            head: None,
            compact_epoch: 0,
        };

        if path.exists() {
            let file = fs::File::open(&path)?;
            let mut lines = BufReader::new(file).lines().peekable();
            while let Some(line_res) = lines.next() {
                let is_last = lines.peek().is_none();
                let line = match line_res {
                    Ok(l) => l,
                    Err(e) if is_last => {
                        let _ = e;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<JournalEntry>(&line) {
                    Ok(entry) => tree.apply_entry(entry),
                    Err(_) if is_last => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        tree.evict_before_compaction();
        Ok(tree)
    }

    pub fn in_memory(session_id: &str, temp_path: PathBuf) -> Self {
        Self {
            id: session_id.to_string(),
            path: temp_path,
            writer: None,
            nodes: HashMap::new(),
            order: Vec::new(),
            children: HashMap::new(),
            labels: HashMap::new(),
            head: None,
            compact_epoch: 0,
        }
    }

    pub fn open_or_create_locked(
        sessions_dir: impl AsRef<Path>,
        session_id: &str,
    ) -> Result<(Self, SessionWriteLock), SessionError> {
        let dir = sessions_dir.as_ref();
        let lock = SessionWriteLock::acquire(dir, session_id)?;
        let tree = Self::open_or_create(dir, session_id)?;
        Ok((tree, lock))
    }

    pub fn open_read_only(
        sessions_dir: impl AsRef<Path>,
        session_id: &str,
    ) -> Result<Self, SessionError> {
        validate_session_id(session_id)?;
        let path = sessions_dir.as_ref().join(format!("{session_id}.jsonl"));
        let mut bytes = Vec::new();
        File::open(&path)?.read_to_end(&mut bytes)?;
        let complete: &[u8] = match bytes.iter().rposition(|b| *b == b'\n') {
            Some(end) => &bytes[..=end],
            None => &[],
        };
        let lines: Vec<&[u8]> = complete
            .split(|b| *b == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .collect();
        let mut tree = Self::in_memory(session_id, PathBuf::new());
        let last = lines.len().saturating_sub(1);
        for (idx, line) in lines.iter().enumerate() {
            match serde_json::from_slice::<JournalEntry>(line) {
                Ok(entry) => tree.apply_entry(entry),
                Err(_) if idx == last => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(tree)
    }

    pub(crate) fn export_active_chain(&self) -> Result<Vec<u8>, SessionError> {
        let mut out = Vec::new();
        for node in self.active_chain() {
            serde_json::to_writer(&mut out, &JournalEntry::Node(node.clone()))?;
            out.push(b'\n');
        }
        if self.compact_epoch > 0 {
            serde_json::to_writer(
                &mut out,
                &JournalEntry::CompactEpoch {
                    epoch: self.compact_epoch,
                },
            )?;
            out.push(b'\n');
        }
        Ok(out)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    pub fn compact_epoch(&self) -> u64 {
        self.compact_epoch
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn get(&self, id: &str) -> Option<&SessionNode> {
        self.nodes.get(id)
    }

    pub fn append_message(&mut self, message: Message) -> Result<NodeId, SessionError> {
        self.append_payload(NodeKind::Message { message })
    }

    pub fn checkpoint(&mut self, label: impl Into<String>) -> Result<NodeId, SessionError> {
        let label = label.into();
        self.append_payload(NodeKind::Checkpoint { label })
    }

    pub fn rewind(
        &mut self,
        target: &str,
        note: impl Into<String>,
    ) -> Result<NodeId, SessionError> {
        let target_id = self.resolve_target(target)?;
        let from_head = self.head.clone().unwrap_or_else(|| target_id.clone());
        let id = self.next_node_id();
        let parent_hash = self
            .nodes
            .get(&target_id)
            .map(|n| n.prefix_hash)
            .unwrap_or([0u8; 32]);
        let payload = NodeKind::RewindNote {
            from_head,
            note: note.into(),
        };
        let prefix_hash = compute_prefix_hash(parent_hash, &payload);
        let node = SessionNode {
            id: id.clone(),
            parent: Some(target_id),
            timestamp_ms: now_ms(),
            payload,
            masked: false,
            prefix_hash,
        };
        self.persist_entry(&JournalEntry::Node(node.clone()))?;
        self.apply_entry(JournalEntry::Node(node));
        Ok(id)
    }

    pub fn set_head(&mut self, target: &str) -> Result<NodeId, SessionError> {
        let target_id = self.resolve_target(target)?;
        let entry = JournalEntry::SetHead {
            head: target_id.clone(),
        };
        self.persist_entry(&entry)?;
        self.apply_entry(entry);
        Ok(target_id)
    }

    pub fn mask_node(&mut self, node_id: &str, masked: bool) -> Result<(), SessionError> {
        let resolved = self.resolve_target(node_id)?;
        let entry = JournalEntry::Mask {
            node_id: resolved,
            masked,
        };
        self.persist_entry(&entry)?;
        self.apply_entry(entry);
        Ok(())
    }

    pub fn bump_compact_epoch(&mut self) -> u64 {
        let next = self.compact_epoch + 1;
        let entry = JournalEntry::CompactEpoch { epoch: next };
        let _ = self.persist_entry(&entry);
        self.apply_entry(entry);
        self.compact_epoch
    }

    pub fn active_compaction_boundary(&self) -> Option<(usize, &SessionNode, Option<&str>)> {
        let chain = self.active_chain();
        for (idx, node) in chain.iter().enumerate().rev() {
            if let NodeKind::CompactionSummary {
                keep_from_node_id, ..
            } = &node.payload
            {
                return Some((idx, node, keep_from_node_id.as_deref()));
            }
        }
        None
    }

    pub fn is_ancestor_of_head(&self, target_id: &str) -> bool {
        let mut cursor = self.head.as_deref();
        let mut seen = HashSet::new();
        while let Some(id) = cursor {
            if id == target_id {
                return true;
            }
            if !seen.insert(id) {
                break;
            }
            cursor = self.nodes.get(id).and_then(|n| n.parent.as_deref());
        }
        false
    }

    pub fn plan_compaction_cut(
        &self,
        keep_recent_messages: usize,
    ) -> Option<(Option<NodeId>, usize, Vec<Message>)> {
        let chain = self.active_chain();
        let mut window: Vec<&SessionNode> = Vec::new();
        let comp_pos = chain
            .iter()
            .rposition(|n| matches!(n.payload, NodeKind::CompactionSummary { .. }));

        if let Some(ci) = comp_pos {
            window.push(chain[ci]);
            if let NodeKind::CompactionSummary {
                keep_from_node_id: Some(kid),
                ..
            } = &chain[ci].payload
            {
                if let Some(k_pos) = chain[..ci].iter().position(|n| n.id == *kid) {
                    for n in &chain[k_pos..ci] {
                        if is_emittable_content_node(n) {
                            window.push(n);
                        }
                    }
                }
            }
            for n in &chain[(ci + 1)..] {
                if is_emittable_content_node(n) {
                    window.push(n);
                }
            }
        } else {
            for n in &chain {
                if is_emittable_content_node(n) {
                    window.push(n);
                }
            }
        }

        let min_keep = keep_recent_messages.max(1);
        if window.len() <= min_keep + 1 {
            return None;
        }
        let mut cut = window.len().saturating_sub(min_keep);
        while cut > 0 {
            let mut moved = false;
            if let NodeKind::Message { message } = &window[cut].payload {
                if message.role == Role::Tool {
                    cut -= 1;
                    moved = true;
                }
            }
            if !moved {
                let mut needed_ids: HashSet<&str> = HashSet::new();
                for n in &window[cut..] {
                    if let NodeKind::Message { message } = &n.payload {
                        for id in message.tool_result_ids() {
                            needed_ids.insert(id);
                        }
                    }
                }
                if !needed_ids.is_empty() {
                    if let Some(earliest) = (0..cut).find(|&idx| {
                        if let NodeKind::Message { message } = &window[idx].payload {
                            message
                                .tool_use_ids()
                                .iter()
                                .any(|id| needed_ids.contains(id))
                        } else {
                            false
                        }
                    }) {
                        cut = earliest;
                        moved = true;
                    }
                }
            }
            if !moved {
                break;
            }
        }

        let min_drop = if matches!(window.first().map(|n| &n.payload), Some(NodeKind::CompactionSummary { .. })) {
            2
        } else {
            1
        };
        if cut < min_drop {
            return None;
        }

        let keep_from = Some(window[cut].id.clone());
        let mut dropped = Vec::new();
        for n in &window[..cut] {
            match &n.payload {
                NodeKind::Message { message } if !message.blocks.is_empty() => {
                    dropped.push(message.clone());
                }
                NodeKind::CompactionSummary { summary, .. } => {
                    dropped.push(Message::user_text(summary.clone()));
                }
                NodeKind::RewindNote { from_head, note } => {
                    dropped.push(Message::user_text(format!(
                        "[rewind from {from_head}: {note}]"
                    )));
                }
                _ => {}
            }
        }
        Some((keep_from, cut, dropped))
    }

    pub fn prepare_compaction_snapshot(
        &self,
        keep_recent_messages: usize,
        task_state: &TaskState,
    ) -> Option<CompactionSnapshot> {
        let anchor_head_id = self.head.clone()?;
        let (keep_from_node_id, dropped_nodes, dropped_messages) =
            self.plan_compaction_cut(keep_recent_messages)?;
        Some(CompactionSnapshot {
            anchor_head_id,
            keep_from_node_id,
            dropped_nodes,
            dropped_messages,
            task_state: task_state.clone(),
        })
    }

    pub fn commit_prepared_compaction(
        &mut self,
        prepared: PreparedCompaction,
        current_conflict_count: usize,
    ) -> Result<Option<CompactionReport>, SessionError> {
        if prepared.conflict_count != current_conflict_count {
            return Ok(None);
        }
        if !self.is_ancestor_of_head(&prepared.anchor_head_id) {
            return Ok(None);
        }
        if let Some(kid) = &prepared.keep_from_node_id {
            if !self.is_ancestor_of_head(kid) {
                return Ok(None);
            }
        }
        let report = self.apply_compaction_commit(
            prepared.keep_from_node_id,
            prepared.dropped_nodes,
            prepared.summary,
        )?;
        Ok(Some(report))
    }

    pub fn compact_active_chain(
        &mut self,
        keep_recent_messages: usize,
        summary: String,
    ) -> Result<CompactionReport, SessionError> {
        let Some((keep_from, dropped_nodes, _)) = self.plan_compaction_cut(keep_recent_messages)
        else {
            let epoch = self.compact_epoch;
            let kept_nodes = self.active_chain().len();
            return Ok(CompactionReport {
                compact_epoch: epoch,
                dropped_nodes: 0,
                kept_nodes,
                summary_node_id: self.head.clone().unwrap_or_default(),
                evicted_media: 0,
                evicted_in_memory: 0,
            });
        };
        self.apply_compaction_commit(keep_from, dropped_nodes, summary)
    }

    fn apply_compaction_commit(
        &mut self,
        keep_from_node_id: Option<NodeId>,
        dropped_nodes: usize,
        summary: String,
    ) -> Result<CompactionReport, SessionError> {
        let next_epoch = self.compact_epoch + 1;
        let summary_hash = *blake3::hash(summary.as_bytes()).as_bytes();
        let evicted_media = self.evict_stale_media(keep_from_node_id.as_deref());
        let summary_node_id = self.append_payload(NodeKind::CompactionSummary {
            summary,
            dropped_nodes,
            compact_epoch: next_epoch,
            summary_hash,
            keep_from_node_id: keep_from_node_id.clone(),
        })?;
        let epoch_entry = JournalEntry::CompactEpoch { epoch: next_epoch };
        self.persist_entry(&epoch_entry)?;
        self.apply_entry(epoch_entry);

        let kept_nodes = self.count_kept_nodes(keep_from_node_id.as_deref(), &summary_node_id);
        let evicted_in_memory = self.evict_before_compaction();
        Ok(CompactionReport {
            compact_epoch: next_epoch,
            dropped_nodes,
            kept_nodes,
            summary_node_id,
            evicted_media,
            evicted_in_memory,
        })
    }

    fn count_kept_nodes(&self, keep_from: Option<&str>, summary_id: &str) -> usize {
        let chain = self.active_chain();
        let Some(s_pos) = chain.iter().position(|n| n.id == summary_id) else {
            return 0;
        };
        let start = keep_from
            .and_then(|kid| chain[..s_pos].iter().position(|n| n.id == kid))
            .unwrap_or(s_pos);
        chain[start..s_pos]
            .iter()
            .filter(|n| is_emittable_content_node(n))
            .count()
    }

    fn evict_stale_media(&mut self, keep_from: Option<&str>) -> usize {
        let chain_ids: Vec<NodeId> = self.active_chain().iter().map(|n| n.id.clone()).collect();
        let start = keep_from
            .and_then(|kid| chain_ids.iter().position(|id| id == kid))
            .unwrap_or(0);
        let mut user_positions = Vec::new();
        for (idx, id) in chain_ids.iter().enumerate().skip(start) {
            if let Some(node) = self.nodes.get(id) {
                if let NodeKind::Message { message } = &node.payload {
                    if message.role == Role::User {
                        user_positions.push(idx);
                    }
                }
            }
        }
        let preserve_from = if user_positions.len() > 2 {
            user_positions[user_positions.len() - 2]
        } else {
            start
        };
        let mut evicted = 0usize;
        for id in &chain_ids[start..preserve_from] {
            if let Some(node) = self.nodes.get_mut(id) {
                if let NodeKind::Message { message } = &mut node.payload {
                    for block in &mut message.blocks {
                        if let ContentBlock::Media {
                            mime_type,
                            data_base64,
                        } = block
                        {
                            let len = data_base64.len();
                            let replacement = format!("[compacted media: {mime_type} ({len}B)]");
                            *block = ContentBlock::Text { text: replacement };
                            evicted += 1;
                        }
                    }
                }
            }
        }
        evicted
    }

    pub fn evict_before_compaction(&mut self) -> usize {
        let chain_ids: Vec<NodeId> = self.active_chain().iter().map(|n| n.id.clone()).collect();
        let Some(comp_idx) = chain_ids.iter().rposition(|id| {
            self.nodes
                .get(id)
                .is_some_and(|n| matches!(n.payload, NodeKind::CompactionSummary { .. }))
        }) else {
            return 0;
        };
        let keep_idx = match self.nodes.get(&chain_ids[comp_idx]).map(|n| &n.payload) {
            Some(NodeKind::CompactionSummary {
                keep_from_node_id: Some(kid),
                ..
            }) => chain_ids[..comp_idx]
                .iter()
                .position(|id| id == kid)
                .unwrap_or(comp_idx),
            _ => comp_idx,
        };
        if keep_idx == 0 {
            return 0;
        }
        let mut protected: HashSet<String> = HashSet::new();
        let mut frontier: Vec<String> = self.labels.values().cloned().collect();
        for (id, node) in &self.nodes {
            if matches!(node.payload, NodeKind::Checkpoint { .. }) {
                frontier.push(id.clone());
            }
        }
        for (parent, kids) in &self.children {
            if kids.len() > 1 {
                frontier.push(parent.clone());
            }
        }
        while let Some(id) = frontier.pop() {
            if protected.insert(id.clone()) {
                if let Some(parent) = self.nodes.get(&id).and_then(|n| n.parent.as_ref()) {
                    frontier.push(parent.clone());
                }
            }
        }
        let mut evicted = 0usize;
        for id in &chain_ids[..keep_idx] {
            if protected.contains(id.as_str()) {
                continue;
            }
            if let Some(node) = self.nodes.get_mut(id) {
                if let NodeKind::Message { message } = &mut node.payload {
                    if !message.blocks.is_empty() {
                        message.blocks.clear();
                        message.blocks.shrink_to_fit();
                        evicted += 1;
                    }
                }
            }
        }
        evicted
    }

    pub fn repair_dangling_tool_uses(&mut self) -> Result<usize, SessionError> {
        let chain = self.active_chain();
        let Some(last_msg_node) = chain
            .iter()
            .rev()
            .find(|n| matches!(n.payload, NodeKind::Message { .. }))
        else {
            return Ok(0);
        };
        let NodeKind::Message { message } = &last_msg_node.payload else {
            return Ok(0);
        };
        if message.role != Role::Assistant {
            return Ok(0);
        }
        let mut dangling = Vec::new();
        for block in &message.blocks {
            if let ContentBlock::ToolUse(tc) = block {
                dangling.push(ToolResult {
                    tool_call_id: tc.id.clone(),
                    name: tc.name.clone(),
                    output: "previous run terminated before tool completion".to_string(),
                    is_error: true,
                });
            }
        }
        if dangling.is_empty() {
            return Ok(0);
        }
        let count = dangling.len();
        self.append_message(Message::tool_results(dangling))?;
        Ok(count)
    }

    pub fn resolve_target(&self, target: &str) -> Result<NodeId, SessionError> {
        if let Some(id) = self.labels.get(target) {
            return Ok(id.clone());
        }
        if self.nodes.contains_key(target) {
            return Ok(target.to_string());
        }
        let mut prefix_matches = self
            .order
            .iter()
            .filter(|id| id.starts_with(target))
            .cloned()
            .collect::<Vec<_>>();
        if prefix_matches.len() == 1 {
            return Ok(prefix_matches.remove(0));
        }
        Err(SessionError::TargetNotFound(target.to_string()))
    }

    pub fn active_chain(&self) -> Vec<&SessionNode> {
        let mut chain = Vec::new();
        let mut cursor = self.head.as_deref();
        let mut seen = HashSet::new();
        while let Some(id) = cursor {
            if !seen.insert(id) {
                break;
            }
            if let Some(node) = self.nodes.get(id) {
                chain.push(node);
                cursor = node.parent.as_deref();
            } else {
                break;
            }
        }
        chain.reverse();
        chain
    }

    pub fn branches(&self) -> Vec<BranchSummary> {
        let mut out = Vec::new();
        for id in &self.order {
            let has_children = self
                .children
                .get(id)
                .map(|c| !c.is_empty())
                .unwrap_or(false);
            if !has_children {
                let mut depth = 0usize;
                let mut last_label = None;
                let mut cur = Some(id.as_str());
                while let Some(nid) = cur {
                    if let Some(node) = self.nodes.get(nid) {
                        depth += 1;
                        if last_label.is_none() {
                            if let NodeKind::Checkpoint { label } = &node.payload {
                                last_label = Some(label.clone());
                            }
                        }
                        cur = node.parent.as_deref();
                    } else {
                        break;
                    }
                }
                out.push(BranchSummary {
                    leaf_id: id.clone(),
                    is_active: self.head.as_deref() == Some(id.as_str()),
                    depth,
                    last_label,
                });
            }
        }
        out
    }

    pub fn render_tree(&self) -> String {
        if self.order.is_empty() {
            return format!("session {} (empty)", self.id);
        }
        let mut out = format!(
            "session {} (nodes={}, epoch={}, head={})\n",
            self.id,
            self.order.len(),
            self.compact_epoch,
            self.head.as_deref().unwrap_or("-")
        );
        let roots: Vec<String> = self
            .order
            .iter()
            .filter(|id| self.nodes.get(*id).and_then(|n| n.parent.as_ref()).is_none())
            .cloned()
            .collect();

        let mut stack: Vec<(String, usize, bool)> = Vec::new();
        for (idx, root) in roots.iter().enumerate().rev() {
            stack.push((root.clone(), 0, idx + 1 == roots.len()));
        }
        let mut visited = HashSet::new();
        let mut rendered = 0usize;

        while let Some((id, depth, is_last)) = stack.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            if rendered >= 500 {
                out.push_str(&format!("... ({} more nodes)\n", self.order.len().saturating_sub(rendered)));
                break;
            }
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            let indent = "  ".repeat(depth.min(24));
            let connector = if is_last { "└── " } else { "├── " };
            let head_mark = if self.head.as_deref() == Some(id.as_str()) { " *" } else { "" };
            let masked_mark = if node.masked { " [masked]" } else { "" };
            let desc = match &node.payload {
                NodeKind::Message { message } => {
                    let preview = message.text_content().replace('\n', " ");
                    let short: String = preview.chars().take(48).collect();
                    format!("{:?}: {}", message.role, short)
                }
                NodeKind::Checkpoint { label } => format!("checkpoint({label})"),
                NodeKind::RewindNote { from_head, note } => {
                    let fh: String = from_head.chars().take(8).collect();
                    format!("rewind(from={fh}, note={note})")
                }
                NodeKind::CompactionSummary {
                    dropped_nodes,
                    compact_epoch,
                    ..
                } => format!("compaction(epoch={compact_epoch}, dropped={dropped_nodes})"),
            };
            let nid: String = node.id.chars().take(8).collect();
            out.push_str(&format!("{indent}{connector}{nid}{head_mark}{masked_mark} {desc}\n"));
            rendered += 1;

            if let Some(kids) = self.children.get(&id) {
                for (idx, kid) in kids.iter().enumerate().rev() {
                    stack.push((kid.clone(), depth + 1, idx + 1 == kids.len()));
                }
            }
        }
        out
    }

    fn append_payload(&mut self, payload: NodeKind) -> Result<NodeId, SessionError> {
        let id = self.next_node_id();
        let parent_hash = self
            .head
            .as_ref()
            .and_then(|h| self.nodes.get(h))
            .map(|n| n.prefix_hash)
            .unwrap_or([0u8; 32]);
        let prefix_hash = compute_prefix_hash(parent_hash, &payload);
        let node = SessionNode {
            id: id.clone(),
            parent: self.head.clone(),
            timestamp_ms: now_ms(),
            payload,
            masked: false,
            prefix_hash,
        };
        self.persist_entry(&JournalEntry::Node(node.clone()))?;
        self.apply_entry(JournalEntry::Node(node));
        Ok(id)
    }

    fn apply_entry(&mut self, entry: JournalEntry) {
        match entry {
            JournalEntry::Node(node) => {
                if let NodeKind::Checkpoint { label } = &node.payload {
                    self.labels.insert(label.clone(), node.id.clone());
                }
                if let Some(parent) = &node.parent {
                    self.children
                        .entry(parent.clone())
                        .or_default()
                        .push(node.id.clone());
                }
                self.head = Some(node.id.clone());
                self.order.push(node.id.clone());
                self.nodes.insert(node.id.clone(), node);
            }
            JournalEntry::SetHead { head } => {
                if self.nodes.contains_key(&head) {
                    self.head = Some(head);
                }
            }
            JournalEntry::Mask { node_id, masked } => {
                if let Some(node) = self.nodes.get_mut(&node_id) {
                    node.masked = masked;
                }
            }
            JournalEntry::CompactEpoch { epoch } => {
                if epoch > self.compact_epoch {
                    self.compact_epoch = epoch;
                }
            }
        }
    }

    fn persist_entry(&mut self, entry: &JournalEntry) -> Result<(), SessionError> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if self.writer.is_none() {
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.writer = Some(BufWriter::new(file));
        }
        let line = serde_json::to_string(entry)?;
        if let Some(w) = self.writer.as_mut() {
            writeln!(w, "{line}")?;
            w.flush()?;
            w.get_ref().sync_data()?;
        }
        Ok(())
    }

    fn next_node_id(&self) -> NodeId {
        let seq = self.order.len() + 1;
        let short_uuid = Uuid::new_v4().simple().to_string();
        format!("n{seq:04}-{}", &short_uuid[..8])
    }
}

pub fn build_prepared_compaction(snapshot: CompactionSnapshot) -> PreparedCompaction {
    build_prepared_compaction_with_handoff(snapshot, None)
}

pub fn build_prepared_compaction_with_handoff(
    snapshot: CompactionSnapshot,
    model_handoff: Option<&str>,
) -> PreparedCompaction {
    let capsule = snapshot.task_state.render_handoff_capsule(1800);
    let mut user_notes = Vec::new();
    let mut tool_counts: HashMap<String, usize> = HashMap::new();
    let mut errors = Vec::new();
    let mut prior_handoff: Option<String> = None;
    let mut findings = Vec::new();
    let mut actions = Vec::new();

    for msg in &snapshot.dropped_messages {
        match msg.role {
            Role::User => {
                let t = msg.text_content();
                let trimmed = t.trim();
                if trimmed.starts_with("[COMPACTED_CONTEXT]") {
                    let (h, pf, pa) = extract_prior_compaction_memory(trimmed);
                    if let Some(ht) = h {
                        prior_handoff = Some(ht);
                    }
                    findings.extend(pf);
                    actions.extend(pa);
                } else if !trimmed.is_empty() {
                    let short: String = trimmed.chars().take(120).collect();
                    user_notes.push(short);
                }
            }
            Role::Assistant => {
                for b in &msg.blocks {
                    match b {
                        ContentBlock::Text { text } => {
                            let clean = collapse_ws(text);
                            if !clean.is_empty() {
                                findings.push(truncate_chars(&clean, 200));
                            }
                        }
                        ContentBlock::ToolUse(tc) => {
                            *tool_counts.entry(tc.name.clone()).or_insert(0) += 1;
                            if let Some(desc) = describe_tool_action(tc) {
                                actions.push(desc);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => {
                for b in &msg.blocks {
                    if let ContentBlock::ToolResult(tr) = b {
                        if tr.is_error {
                            let short: String = tr.output.chars().take(100).collect();
                            errors.push(format!("{}: {short}", tr.name));
                        }
                    }
                }
            }
            Role::System => {}
        }
    }

    let mut summary = String::new();
    summary.push_str("[COMPACTED_CONTEXT]\n");
    summary.push_str(&capsule);
    if !summary.ends_with('\n') {
        summary.push('\n');
    }

    let chosen_handoff = model_handoff
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 3200))
        .or_else(|| prior_handoff.map(|s| truncate_chars(&s, 2400)));
    if let Some(handoff) = chosen_handoff {
        summary.push_str("handoff_summary:\n");
        summary.push_str(&handoff);
        if !summary.ends_with('\n') {
            summary.push('\n');
        }
    }

    let kept_findings = dedup_recent_bounded(&findings, 6, 700);
    if !kept_findings.is_empty() {
        summary.push_str("assistant_findings:\n");
        for f in kept_findings {
            summary.push_str(&format!("- {f}\n"));
        }
    }

    let kept_actions = dedup_recent_bounded(&actions, 16, 1100);
    if !kept_actions.is_empty() {
        summary.push_str("inspected_or_executed:\n");
        for a in kept_actions {
            summary.push_str(&format!("- {a}\n"));
        }
    }

    if !user_notes.is_empty() {
        summary.push_str("earlier_user_requests:\n");
        for note in user_notes.iter().rev().take(4).collect::<Vec<_>>().into_iter().rev() {
            summary.push_str(&format!("- {note}\n"));
        }
    }
    if !tool_counts.is_empty() {
        let mut pairs: Vec<(String, usize)> = tool_counts.into_iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let formatted: Vec<String> = pairs.into_iter().map(|(k, v)| format!("{k}x{v}")).collect();
        summary.push_str(&format!("compacted_tools: {}\n", formatted.join(", ")));
    }
    if !errors.is_empty() {
        summary.push_str("compacted_errors:\n");
        for err in errors.iter().rev().take(3).collect::<Vec<_>>().into_iter().rev() {
            summary.push_str(&format!("- {err}\n"));
        }
    }

    PreparedCompaction {
        anchor_head_id: snapshot.anchor_head_id,
        keep_from_node_id: snapshot.keep_from_node_id,
        dropped_nodes: snapshot.dropped_nodes,
        summary,
        task_state_rev: snapshot.task_state.revision,
        conflict_count: snapshot.task_state.active_conflicts.len(),
    }
}

fn collapse_ws(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

fn describe_tool_action(tc: &ToolCall) -> Option<String> {
    match tc.name.as_str() {
        "exec" | "sh" => {
            let cmd = tc.arguments.get("cmd").and_then(|v| v.as_str())?;
            let clean = collapse_ws(cmd);
            if clean.is_empty() {
                None
            } else {
                Some(format!("{}: {}", tc.name, truncate_chars(&clean, 96)))
            }
        }
        "patch" => {
            let op = tc
                .arguments
                .get("op")
                .and_then(|v| v.as_str())
                .unwrap_or("op");
            let path = tc
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            match (
                tc.arguments.get("start_line").and_then(|v| v.as_u64()),
                tc.arguments.get("end_line").and_then(|v| v.as_u64()),
            ) {
                (Some(s), Some(e)) => Some(format!("patch({op} {path} L{s}..{e})")),
                (Some(s), None) => Some(format!("patch({op} {path} L{s})")),
                _ => Some(format!("patch({op} {path})")),
            }
        }
        "ctx" => {
            let op = tc
                .arguments
                .get("op")
                .and_then(|v| v.as_str())
                .unwrap_or("op");
            let extra = tc
                .arguments
                .get("label")
                .or_else(|| tc.arguments.get("blob"))
                .or_else(|| tc.arguments.get("target"))
                .and_then(|v| v.as_str());
            match extra {
                Some(v) if !v.is_empty() => Some(format!("ctx({op} {v})")),
                _ => Some(format!("ctx({op})")),
            }
        }
        other => {
            let args = serde_json::to_string(&tc.arguments).unwrap_or_default();
            Some(format!("{other}({})", truncate_chars(&collapse_ws(&args), 80)))
        }
    }
}

fn dedup_recent_bounded(items: &[String], max_items: usize, max_chars: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut rev_kept = Vec::new();
    let mut used_chars = 0usize;
    for item in items.iter().rev() {
        let trimmed = item.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        let len = trimmed.chars().count();
        if !rev_kept.is_empty() && (rev_kept.len() >= max_items || used_chars + len > max_chars) {
            break;
        }
        used_chars += len;
        rev_kept.push(trimmed.to_string());
    }
    rev_kept.reverse();
    rev_kept
}

fn extract_prior_compaction_memory(text: &str) -> (Option<String>, Vec<String>, Vec<String>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Handoff,
        Findings,
        Actions,
    }
    let mut section = Section::None;
    let mut handoff_lines = Vec::new();
    let mut findings = Vec::new();
    let mut actions = Vec::new();
    for line in text.lines() {
        match line {
            "handoff_summary:" => section = Section::Handoff,
            "assistant_findings:" => section = Section::Findings,
            "inspected_or_executed:" => section = Section::Actions,
            "earlier_user_requests:" => section = Section::None,
            _ if line.starts_with("compacted_tools:") || line == "compacted_errors:" => {
                section = Section::None;
            }
            _ => match section {
                Section::None => {}
                Section::Handoff => {
                    if !line.trim().is_empty() || !handoff_lines.is_empty() {
                        handoff_lines.push(line);
                    }
                }
                Section::Findings => {
                    if let Some(item) = line.strip_prefix("- ") {
                        findings.push(item.to_string());
                    }
                }
                Section::Actions => {
                    if let Some(item) = line.strip_prefix("- ") {
                        actions.push(item.to_string());
                    }
                }
            },
        }
    }
    let handoff_str = handoff_lines.join("\n").trim().to_string();
    let handoff = (!handoff_str.is_empty()).then_some(handoff_str);
    (handoff, findings, actions)
}

fn is_emittable_content_node(node: &SessionNode) -> bool {
    match &node.payload {
        NodeKind::Message { message } => !message.blocks.is_empty(),
        NodeKind::RewindNote { .. } => true,
        NodeKind::Checkpoint { .. } | NodeKind::CompactionSummary { .. } => false,
    }
}

fn compute_prefix_hash(parent_hash: [u8; 32], payload: &NodeKind) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&parent_hash);
    let encoded = serde_json::to_vec(payload).unwrap_or_default();
    hasher.update(&encoded);
    *hasher.finalize().as_bytes()
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
