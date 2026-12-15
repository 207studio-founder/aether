use crate::prompt::estimate_tokens;
use crate::types::ToolResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum TaskStateError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptIdentity {
    pub task_id: String,
    pub run_id: String,
    pub turn_id: String,
    pub attempt_id: String,
}

impl AttemptIdentity {
    pub fn new(task_id: impl Into<String>, run_id: impl Into<String>, turn_id: impl Into<String>) -> Self {
        let short = Uuid::new_v4().simple().to_string();
        Self {
            task_id: task_id.into(),
            run_id: run_id.into(),
            turn_id: turn_id.into(),
            attempt_id: format!("att_{}", &short[..10]),
        }
    }

    pub fn next_attempt(&self) -> Self {
        let short = Uuid::new_v4().simple().to_string();
        Self {
            task_id: self.task_id.clone(),
            run_id: self.run_id.clone(),
            turn_id: self.turn_id.clone(),
            attempt_id: format!("att_{}", &short[..10]),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskState {
    pub task_id: String,
    pub goal: String,
    pub latest_instruction: String,
    pub constraints: Vec<String>,
    pub decisions: Vec<String>,
    pub changed_files: BTreeMap<String, String>,
    pub verified_results: Vec<String>,
    pub pending_effects: Vec<String>,
    pub evidence_refs: Vec<String>,
    pub next_action: String,
    pub revision: u64,
}

impl TaskState {
    pub fn new(task_id: impl Into<String>, goal: impl Into<String>) -> Self {
        let g = goal.into();
        Self {
            task_id: task_id.into(),
            goal: g.clone(),
            latest_instruction: g,
            constraints: Vec::new(),
            decisions: Vec::new(),
            changed_files: BTreeMap::new(),
            verified_results: Vec::new(),
            pending_effects: Vec::new(),
            evidence_refs: Vec::new(),
            next_action: String::new(),
            revision: 1,
        }
    }

    pub fn load_or_create(path: impl AsRef<Path>, task_id: &str, goal: &str) -> Result<Self, TaskStateError> {
        let p = path.as_ref();
        if p.exists() {
            let mut loaded = Self::load(p)?;
            if !goal.is_empty() && loaded.latest_instruction != goal {
                loaded.latest_instruction = goal.to_string();
                loaded.revision += 1;
            }
            return Ok(loaded);
        }
        Ok(Self::new(task_id, goal))
    }

    pub fn record_changed_file(&mut self, path: impl Into<String>, blake3_hex: impl Into<String>) {
        self.changed_files.insert(path.into(), blake3_hex.into());
        self.revision += 1;
    }

    pub fn record_verification(&mut self, summary: impl Into<String>) {
        self.verified_results.push(summary.into());
        if self.verified_results.len() > 24 {
            self.verified_results.remove(0);
        }
        self.revision += 1;
    }

    pub fn record_evidence(&mut self, handle: impl Into<String>) {
        let h = handle.into();
        if !self.evidence_refs.contains(&h) {
            self.evidence_refs.push(h);
        }
        self.revision += 1;
    }

    pub fn render_handoff_capsule(&self, max_tokens: usize) -> String {
        let mut out = String::new();
        out.push_str(&format!("[TASK_STATE rev={} id={}]\n", self.revision, self.task_id));
        out.push_str(&format!("goal: {}\n", self.goal));
        if self.latest_instruction != self.goal && !self.latest_instruction.is_empty() {
            out.push_str(&format!("latest_instruction: {}\n", self.latest_instruction));
        }
        if !self.constraints.is_empty() {
            out.push_str("constraints:\n");
            for c in &self.constraints {
                out.push_str(&format!("- {c}\n"));
            }
        }
        if !self.decisions.is_empty() {
            out.push_str("decisions:\n");
            for d in self.decisions.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
                out.push_str(&format!("- {d}\n"));
            }
        }
        if !self.changed_files.is_empty() {
            out.push_str("changed_files:\n");
            for (p, h) in &self.changed_files {
                let short: String = h.chars().take(12).collect();
                out.push_str(&format!("- {p} (blake3:{short})\n"));
            }
        }
        if !self.verified_results.is_empty() {
            out.push_str("verified_results:\n");
            for v in self.verified_results.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
                out.push_str(&format!("- {v}\n"));
            }
        }
        if !self.pending_effects.is_empty() {
            out.push_str("pending_effects:\n");
            for e in &self.pending_effects {
                out.push_str(&format!("- {e}\n"));
            }
        }
        if !self.evidence_refs.is_empty() {
            out.push_str(&format!("evidence_refs: {}\n", self.evidence_refs.join(", ")));
        }
        if !self.next_action.is_empty() {
            out.push_str(&format!("next_action: {}\n", self.next_action));
        }

        if estimate_tokens(&out) > max_tokens {
            let max_bytes = max_tokens.saturating_mul(3);
            let mut cut = max_bytes.min(out.len());
            while cut > 0 && !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            out.push_str("\n[truncated to capsule budget]");
        }
        out
    }

    pub fn save_atomic(&self, path: impl AsRef<Path>) -> Result<(), TaskStateError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_vec_pretty(self)?;
        atomic_write(path, &encoded)?;
        Ok(())
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, TaskStateError> {
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReceipt {
    pub key: String,
    pub attempt_id: String,
    pub tool_name: String,
    pub result: ToolResult,
}

pub struct ToolReceiptLedger {
    path: Option<PathBuf>,
    receipts: HashMap<String, ToolReceipt>,
}

impl ToolReceiptLedger {
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self, TaskStateError> {
        let path = path.as_ref().to_path_buf();
        let mut receipts = HashMap::new();
        if path.exists() {
            let file = fs::File::open(&path)?;
            let mut lines = BufReader::new(file).lines().peekable();
            while let Some(line_res) = lines.next() {
                let is_last = lines.peek().is_none();
                let line = match line_res {
                    Ok(l) => l,
                    Err(_) if is_last => break,
                    Err(e) => return Err(e.into()),
                };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<ToolReceipt>(&line) {
                    Ok(rec) => {
                        receipts.insert(rec.key.clone(), rec);
                    }
                    Err(_) if is_last => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(Self {
            path: Some(path),
            receipts,
        })
    }

    pub fn in_memory() -> Self {
        Self {
            path: None,
            receipts: HashMap::new(),
        }
    }

    pub fn compute_key(turn_id: &str, tool_name: &str, args: &Value, call_seq: u64) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(turn_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(tool_name.as_bytes());
        hasher.update(b"\0");
        let canonical = canonical_json(args);
        hasher.update(canonical.as_bytes());
        hasher.update(b"\0");
        hasher.update(&call_seq.to_le_bytes());
        hasher.finalize().to_hex().to_string()
    }

    pub fn lookup(&self, key: &str) -> Option<&ToolReceipt> {
        self.receipts.get(key)
    }

    pub fn len(&self) -> usize {
        self.receipts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.receipts.is_empty()
    }

    pub fn record(&mut self, receipt: ToolReceipt) -> Result<(), TaskStateError> {
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let line = serde_json::to_string(&receipt)?;
            let mut f = OpenOptions::new().create(true).append(true).open(path)?;
            writeln!(f, "{line}")?;
            f.sync_all()?;
        }
        self.receipts.insert(receipt.key.clone(), receipt);
        Ok(())
    }
}

pub struct DeterministicGate {
    state_path: PathBuf,
    hashes: HashMap<String, String>,
}

impl DeterministicGate {
    pub fn open_or_create(state_path: impl AsRef<Path>) -> Result<Self, TaskStateError> {
        let state_path = state_path.as_ref().to_path_buf();
        let hashes = if state_path.exists() {
            let raw = fs::read_to_string(&state_path)?;
            serde_json::from_str(&raw)?
        } else {
            HashMap::new()
        };
        Ok(Self { state_path, hashes })
    }

    pub fn has_material_change(&mut self, scope: &str, input_bytes: &[u8]) -> Result<bool, TaskStateError> {
        let digest = blake3::hash(input_bytes).to_hex().to_string();
        if self.hashes.get(scope).map(String::as_str) == Some(digest.as_str()) {
            return Ok(false);
        }
        self.hashes.insert(scope.to_string(), digest);
        let encoded = serde_json::to_vec_pretty(&self.hashes)?;
        atomic_write(&self.state_path, &encoded)?;
        Ok(true)
    }
}

fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut out = String::from("{");
            for (idx, (k, val)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(val));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => other.to_string(),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}
