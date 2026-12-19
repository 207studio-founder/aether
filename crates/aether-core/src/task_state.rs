use crate::prompt::estimate_tokens;
use crate::types::ToolResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_CAPSULE_TOKENS: usize = 2_000;
const MAX_IN_MEMORY_RECEIPTS: usize = 256;
const MAX_REQUIREMENTS: usize = 32;
const MAX_CONFLICTS: usize = 16;
const MAX_DRIFTS: usize = 16;
const MAX_EVIDENCE_REFS: usize = 64;
const MAX_DECISIONS: usize = 32;
const MAX_CONSTRAINTS: usize = 32;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementPolarity {
    Must,
    MustNot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementEntry {
    pub id: String,
    pub text: String,
    pub polarity: RequirementPolarity,
    pub active: bool,
    #[serde(default)]
    pub superseded_by: Option<String>,
    pub source: String,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementConflict {
    pub older_id: String,
    pub older_text: String,
    pub newer_id: String,
    pub newer_text: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistenceDrift {
    pub path: String,
    pub recorded_blake3: String,
    #[serde(default)]
    pub current_blake3: Option<String>,
    pub kind: String,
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
    #[serde(default)]
    pub requirements: Vec<RequirementEntry>,
    #[serde(default)]
    pub active_conflicts: Vec<RequirementConflict>,
    #[serde(default)]
    pub persistence_drifts: Vec<PersistenceDrift>,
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
            requirements: Vec::new(),
            active_conflicts: Vec::new(),
            persistence_drifts: Vec::new(),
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

    pub fn record_constraint(&mut self, text: impl Into<String>) {
        let val = text.into();
        if !val.trim().is_empty() && !self.constraints.contains(&val) {
            self.constraints.push(val);
            if self.constraints.len() > MAX_CONSTRAINTS {
                let drop_n = self.constraints.len() - MAX_CONSTRAINTS;
                self.constraints.drain(0..drop_n);
            }
            self.revision += 1;
        }
    }

    pub fn record_decision(&mut self, text: impl Into<String>) {
        let val = text.into();
        if !val.trim().is_empty() && !self.decisions.contains(&val) {
            self.decisions.push(val);
            if self.decisions.len() > MAX_DECISIONS {
                let drop_n = self.decisions.len() - MAX_DECISIONS;
                self.decisions.drain(0..drop_n);
            }
            self.revision += 1;
        }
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
            if self.evidence_refs.len() > MAX_EVIDENCE_REFS {
                let drop_n = self.evidence_refs.len() - MAX_EVIDENCE_REFS;
                self.evidence_refs.drain(0..drop_n);
            }
        }
        self.revision += 1;
    }

    pub fn ingest_instruction(&mut self, text: &str, source: &str) -> Vec<RequirementConflict> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if self.latest_instruction != trimmed {
            self.latest_instruction = trimmed.to_string();
            self.revision += 1;
        }
        let mut newly_detected = Vec::new();
        for clause in extract_requirement_clauses(trimmed) {
            let Some((polarity, has_override)) = classify_clause_polarity(&clause) else {
                continue;
            };
            let normalized = clause.trim().to_string();
            if normalized.is_empty() {
                continue;
            }
            if self
                .requirements
                .iter()
                .any(|r| r.active && r.polarity == polarity && r.text == normalized)
            {
                continue;
            }
            let next_rev = self.revision + 1;
            let new_id = format!("req_{next_rev}_{}", self.requirements.len() + 1);
            let new_tokens = extract_topic_tokens(&normalized);
            for older in &self.requirements {
                if !older.active {
                    continue;
                }
                let older_tokens = extract_topic_tokens(&older.text);
                let overlap = topic_overlap_count(&older_tokens, &new_tokens);
                let min_need = if older_tokens.len().min(new_tokens.len()) <= 2 {
                    1
                } else {
                    2
                };
                if overlap >= min_need && (older.polarity != polarity || has_override) {
                    let reason = if older.polarity != polarity {
                        "polarity_conflict".to_string()
                    } else {
                        "override_cue".to_string()
                    };
                    let conflict = RequirementConflict {
                        older_id: older.id.clone(),
                        older_text: older.text.clone(),
                        newer_id: new_id.clone(),
                        newer_text: normalized.clone(),
                        reason,
                    };
                    let dup = self.active_conflicts.iter().any(|c| {
                        c.older_id == conflict.older_id && c.newer_text == conflict.newer_text
                    });
                    if !dup {
                        self.active_conflicts.push(conflict.clone());
                        if self.active_conflicts.len() > MAX_CONFLICTS {
                            let drop_n = self.active_conflicts.len() - MAX_CONFLICTS;
                            self.active_conflicts.drain(0..drop_n);
                        }
                        newly_detected.push(conflict);
                    }
                }
            }
            self.revision = next_rev;
            self.requirements.push(RequirementEntry {
                id: new_id,
                text: normalized,
                polarity,
                active: true,
                superseded_by: None,
                source: source.to_string(),
                revision: self.revision,
            });
            if self.requirements.len() > MAX_REQUIREMENTS {
                let drop_n = self.requirements.len() - MAX_REQUIREMENTS;
                self.requirements.drain(0..drop_n);
            }
        }
        newly_detected
    }

    pub fn detect_persistence_drift(&mut self, workspace: &Path) -> Vec<PersistenceDrift> {
        let mut drifts = Vec::new();
        for (rel_path, recorded_hash) in &self.changed_files {
            let candidate = Path::new(rel_path);
            let full = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                workspace.join(candidate)
            };
            match File::open(&full) {
                Ok(mut f) => {
                    let mut hasher = blake3::Hasher::new();
                    if std::io::copy(&mut f, &mut hasher).is_ok() {
                        let actual = hasher.finalize().to_hex().to_string();
                        if !hashes_match(recorded_hash, &actual) {
                            drifts.push(PersistenceDrift {
                                path: rel_path.clone(),
                                recorded_blake3: recorded_hash.clone(),
                                current_blake3: Some(actual),
                                kind: "modified_externally".to_string(),
                            });
                        }
                    }
                }
                Err(_) => {
                    drifts.push(PersistenceDrift {
                        path: rel_path.clone(),
                        recorded_blake3: recorded_hash.clone(),
                        current_blake3: None,
                        kind: "deleted_externally".to_string(),
                    });
                }
            }
        }
        if drifts.len() > MAX_DRIFTS {
            drifts.truncate(MAX_DRIFTS);
        }
        if self.persistence_drifts != drifts {
            self.persistence_drifts = drifts.clone();
            self.revision += 1;
        }
        drifts
    }

    pub fn render_default_capsule(&self) -> String {
        self.render_handoff_capsule(DEFAULT_CAPSULE_TOKENS)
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
        let active_reqs: Vec<&RequirementEntry> =
            self.requirements.iter().filter(|r| r.active).collect();
        if !active_reqs.is_empty() {
            out.push_str("requirements:\n");
            for r in active_reqs.iter().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
                let tag = match r.polarity {
                    RequirementPolarity::Must => "MUST",
                    RequirementPolarity::MustNot => "MUST_NOT",
                };
                out.push_str(&format!("- [{tag}] {} ({})\n", r.text, r.id));
            }
        }
        if !self.active_conflicts.is_empty() {
            out.push_str("active_conflicts:\n");
            for c in &self.active_conflicts {
                out.push_str(&format!(
                    "- [{}] '{}' vs '{}' ({})\n",
                    c.reason, c.older_text, c.newer_text, c.older_id
                ));
            }
        }
        if !self.persistence_drifts.is_empty() {
            out.push_str("persistence_drifts:\n");
            for d in &self.persistence_drifts {
                out.push_str(&format!("- {}: {}\n", d.kind, d.path));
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
    writer: Option<File>,
    receipts: HashMap<String, ToolReceipt>,
    order: VecDeque<String>,
}

impl ToolReceiptLedger {
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self, TaskStateError> {
        let path = path.as_ref().to_path_buf();
        let mut receipts = HashMap::new();
        let mut order = VecDeque::new();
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
                        insert_bounded_receipt(&mut receipts, &mut order, rec);
                    }
                    Err(_) if is_last => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(Self {
            path: Some(path),
            writer: None,
            receipts,
            order,
        })
    }

    pub fn in_memory() -> Self {
        Self {
            path: None,
            writer: None,
            receipts: HashMap::new(),
            order: VecDeque::new(),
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
            if self.writer.is_none() {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                self.writer = Some(OpenOptions::new().create(true).append(true).open(path)?);
            }
            if let Some(f) = self.writer.as_mut() {
                let line = serde_json::to_string(&receipt)?;
                writeln!(f, "{line}")?;
                f.sync_data()?;
            }
        }
        insert_bounded_receipt(&mut self.receipts, &mut self.order, receipt);
        Ok(())
    }
}

fn insert_bounded_receipt(
    receipts: &mut HashMap<String, ToolReceipt>,
    order: &mut VecDeque<String>,
    receipt: ToolReceipt,
) {
    let key = receipt.key.clone();
    let is_new = !receipts.contains_key(&key);
    receipts.insert(key.clone(), receipt);
    if is_new {
        order.push_back(key);
        while receipts.len() > MAX_IN_MEMORY_RECEIPTS {
            if let Some(oldest) = order.pop_front() {
                receipts.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

fn hashes_match(recorded: &str, actual: &str) -> bool {
    if recorded.len() <= actual.len() {
        actual.starts_with(recorded)
    } else {
        recorded.starts_with(actual)
    }
}

fn extract_requirement_clauses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        for part in line.split(['.', ';', '\n']) {
            let s = part.trim().trim_start_matches(['-', '*', '•']).trim();
            if !s.is_empty() && s.len() <= 240 {
                out.push(s.to_string());
            }
        }
    }
    out
}

fn classify_clause_polarity(clause: &str) -> Option<(RequirementPolarity, bool)> {
    let lower = clause.to_ascii_lowercase();
    let has_override = lower.contains("instead")
        || lower.contains("actually")
        || lower.contains("override")
        || clause.contains("말고")
        || clause.contains("대신")
        || clause.contains("변경");
    let has_neg = lower.contains("never ")
        || lower.contains("do not ")
        || lower.contains("don't ")
        || lower.contains("must not ")
        || lower.contains("no ")
        || lower.contains("avoid ")
        || lower.contains("without ")
        || clause.contains("하지 마")
        || clause.contains("하지마")
        || clause.contains("금지")
        || clause.contains("ㄴㄴ")
        || clause.contains("말고")
        || clause.contains("없이");
    if has_neg {
        return Some((RequirementPolarity::MustNot, has_override));
    }
    let has_pos = lower.contains("must ")
        || lower.contains("always ")
        || lower.contains("keep ")
        || lower.contains("only ")
        || lower.contains("require")
        || lower.contains("preserve")
        || lower.contains("enable")
        || clause.contains("유지")
        || clause.contains("필수")
        || clause.contains("해제")
        || clause.contains("반드시")
        || clause.contains("꼭");
    if has_pos {
        return Some((RequirementPolarity::Must, has_override));
    }
    None
}

fn extract_topic_tokens(clause: &str) -> HashSet<String> {
    let stop: HashSet<&str> = [
        "never", "must", "not", "keep", "always", "only", "the", "and", "for", "with",
        "that", "this", "from", "into", "instead", "actually", "override", "avoid",
        "without", "require", "required", "유지", "필수", "금지", "하지", "말고", "대신",
        "변경", "반드시", "없이",
    ]
    .into_iter()
    .collect();
    let mut tokens = HashSet::new();
    let mut cur = String::new();
    for ch in clause.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            push_topic_token(&cur, &stop, &mut tokens);
            cur.clear();
        }
    }
    if !cur.is_empty() {
        push_topic_token(&cur, &stop, &mut tokens);
    }
    tokens
}

fn push_topic_token(raw: &str, stop: &HashSet<&str>, out: &mut HashSet<String>) {
    if stop.contains(raw) {
        return;
    }
    let char_count = raw.chars().count();
    let is_ko = raw.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
    if (is_ko && char_count >= 2) || (!is_ko && char_count >= 3) {
        out.insert(raw.to_string());
    }
}

fn topic_overlap_count(a: &HashSet<String>, b: &HashSet<String>) -> usize {
    a.iter()
        .filter(|tok| {
            b.contains(*tok)
                || b.iter().any(|other| {
                    let min_len = tok.chars().count().min(other.chars().count());
                    min_len >= 2 && (tok.starts_with(other.as_str()) || other.starts_with(tok.as_str()))
                })
        })
        .count()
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

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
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

#[cfg(test)]
mod capsule_budget_tests {
    use super::*;

    fn minimal_state() -> TaskState {
        let mut state = TaskState::new("t-1", "Ship role profiles and session fork");
        state.constraints.push("Zero new dependencies".into());
        state.next_action = "Run cargo test".into();
        state
    }

    #[test]
    fn minimal_capsule_renders_in_at_most_63_tokens() {
        let capsule = minimal_state().render_default_capsule();
        assert!(capsule.contains("goal: Ship role profiles and session fork"));
        assert!(capsule.contains("next_action: Run cargo test"));
        assert!(estimate_tokens(&capsule) <= 63, "{}", estimate_tokens(&capsule));
        let bare = TaskState::new("t-1", "fix bug").render_default_capsule();
        assert!(estimate_tokens(&bare) <= 63, "{}", estimate_tokens(&bare));
    }

    #[test]
    fn default_capsule_budget_is_2000_tokens_and_matches_explicit_budget() {
        let state = minimal_state();
        assert_eq!(DEFAULT_CAPSULE_TOKENS, 2_000);
        assert_eq!(
            state.render_default_capsule(),
            state.render_handoff_capsule(2_000)
        );
    }

    #[test]
    fn capsule_budget_truncates_oversized_state() {
        let mut state = minimal_state();
        for i in 0..30 {
            state.record_decision(format!("decision number {i} with a fairly long explanation attached"));
        }
        let full = state.render_handoff_capsule(2_000);
        let tight = state.render_handoff_capsule(63);
        assert!(!full.contains("[truncated to capsule budget]"));
        assert!(tight.contains("[truncated to capsule budget]"));
        assert!(tight.len() < full.len());
    }
}
