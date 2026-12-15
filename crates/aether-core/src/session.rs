use crate::types::Message;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use uuid::Uuid;

pub type NodeId = String;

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

pub struct SessionTree {
    id: String,
    path: PathBuf,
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
        Ok(tree)
    }

    pub fn in_memory(session_id: &str, temp_path: PathBuf) -> Self {
        Self {
            id: session_id.to_string(),
            path: temp_path,
            nodes: HashMap::new(),
            order: Vec::new(),
            children: HashMap::new(),
            labels: HashMap::new(),
            head: None,
            compact_epoch: 0,
        }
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

    fn persist_entry(&self, entry: &JournalEntry) -> Result<(), SessionError> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let line = serde_json::to_string(entry)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{line}")?;
        file.sync_all()?;
        Ok(())
    }

    fn next_node_id(&self) -> NodeId {
        let seq = self.order.len() + 1;
        let short_uuid = Uuid::new_v4().simple().to_string();
        format!("n{seq:04}-{}", &short_uuid[..8])
    }
}

fn compute_prefix_hash(parent_hash: [u8; 32], payload: &NodeKind) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&parent_hash);
    let encoded = serde_json::to_vec(payload).unwrap_or_default();
    hasher.update(&encoded);
    *hasher.finalize().as_bytes()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
