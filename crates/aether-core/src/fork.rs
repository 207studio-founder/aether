use crate::context::ContextAssembler;
use crate::prompt::estimate_tokens;
use crate::session::{
    now_ms, validate_session_id, NodeId, SessionError, SessionLockBusy, SessionTree,
};
use crate::task_state::{atomic_write, TaskState, DEFAULT_CAPSULE_TOKENS};
use crate::types::{Message, Role};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use uuid::Uuid;

pub const DEFAULT_FORK_MAX_TOKENS: usize = 4_000;
pub const DEFAULT_EPHEMERAL_MAX_AGE_SECS: u64 = 86_400;
const FORK_ID_PREFIX: &str = "f_";
const FORK_ID_HEX_LEN: usize = 12;
const EPHEMERAL_EXT: &str = "ephemeral";
const MESSAGE_OVERHEAD_TOKENS: usize = 6;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkContextMode {
    Full,
    #[default]
    Thin,
}

fn default_fork_max_tokens() -> usize {
    DEFAULT_FORK_MAX_TOKENS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkRequest {
    pub parent_session_id: String,
    #[serde(default)]
    pub context: ForkContextMode,
    #[serde(default = "default_fork_max_tokens")]
    pub max_tokens: usize,
    #[serde(default)]
    pub ephemeral: bool,
}

impl ForkRequest {
    pub fn new(parent_session_id: impl Into<String>) -> Self {
        Self {
            parent_session_id: parent_session_id.into(),
            context: ForkContextMode::Thin,
            max_tokens: DEFAULT_FORK_MAX_TOKENS,
            ephemeral: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkResult {
    pub session_id: String,
    pub parent: String,
    pub at: Option<NodeId>,
    pub nodes: usize,
    pub context_tokens: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct EphemeralMarker {
    parent: String,
    created_ms: u64,
}

#[derive(Debug)]
pub struct SessionWriteLock {
    file: File,
    path: PathBuf,
    session_id: String,
}

impl SessionWriteLock {
    pub fn acquire(
        sessions_dir: impl AsRef<Path>,
        session_id: &str,
    ) -> Result<Self, SessionError> {
        validate_session_id(session_id)?;
        let dir = sessions_dir.as_ref();
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{session_id}.lock"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                path,
                session_id: session_id.to_string(),
            }),
            Err(TryLockError::WouldBlock) => Err(SessionLockBusy {
                session_id: session_id.to_string(),
            }
            .into()),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionWriteLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn fork_session(
    sessions_dir: impl AsRef<Path>,
    request: &ForkRequest,
    task_state: Option<&TaskState>,
) -> Result<ForkResult, SessionError> {
    let dir = sessions_dir.as_ref();
    let parent = SessionTree::open_read_only(dir, &request.parent_session_id)?;
    let at = parent.head().map(str::to_string);
    let fork_id = new_fork_id(dir);

    let (bytes, nodes, context_tokens) = match request.context {
        ForkContextMode::Full => {
            let messages = ContextAssembler::new()
                .assemble_with_system(&parent, "")
                .messages;
            let tokens = messages.iter().map(Message::estimated_tokens).sum();
            let chain_nodes = parent.active_chain().len();
            (parent.export_active_chain()?, chain_nodes, tokens)
        }
        ForkContextMode::Thin => {
            let messages = thin_messages(&parent, request.max_tokens, task_state);
            let tokens = messages.iter().map(Message::estimated_tokens).sum();
            let mut thin = SessionTree::in_memory(&fork_id, PathBuf::new());
            for message in &messages {
                thin.append_message(message.clone())?;
            }
            (thin.export_active_chain()?, messages.len(), tokens)
        }
    };

    fs::create_dir_all(dir)?;
    if request.ephemeral {
        let marker = EphemeralMarker {
            parent: request.parent_session_id.clone(),
            created_ms: now_ms(),
        };
        atomic_write(
            &dir.join(format!("{fork_id}.{EPHEMERAL_EXT}")),
            &serde_json::to_vec(&marker)?,
        )?;
    }
    atomic_write(&dir.join(format!("{fork_id}.jsonl")), &bytes)?;

    Ok(ForkResult {
        session_id: fork_id,
        parent: request.parent_session_id.clone(),
        at,
        nodes,
        context_tokens,
    })
}

pub fn sweep_expired_ephemeral_forks(
    sessions_dir: impl AsRef<Path>,
    max_age_secs: u64,
) -> Result<usize, SessionError> {
    let dir = sessions_dir.as_ref();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let now = now_ms();
    let max_age_ms = max_age_secs.saturating_mul(1000);
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let marker_path = entry.path();
        if marker_path.extension().and_then(|e| e.to_str()) != Some(EPHEMERAL_EXT) {
            continue;
        }
        let Some(id) = marker_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| is_fork_id(s))
            .map(str::to_string)
        else {
            continue;
        };
        let Some(created_ms) = marker_created_ms(&marker_path) else {
            continue;
        };
        if now.saturating_sub(created_ms) < max_age_ms {
            continue;
        }
        let Ok(lock) = SessionWriteLock::acquire(dir, &id) else {
            continue;
        };
        let jsonl_gone = match fs::remove_file(dir.join(format!("{id}.jsonl"))) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        let marker_gone = jsonl_gone && fs::remove_file(&marker_path).is_ok();
        let lock_path = lock.path().to_path_buf();
        drop(lock);
        if marker_gone {
            let _ = fs::remove_file(lock_path);
            removed += 1;
        }
    }
    Ok(removed)
}

fn thin_messages(
    parent: &SessionTree,
    max_tokens: usize,
    task_state: Option<&TaskState>,
) -> Vec<Message> {
    let assembled = ContextAssembler::new().assemble_with_system(parent, "");
    let anchored = assembled.cache_anchor_index == Some(0);
    let mut all = assembled.messages;
    let anchor = if anchored && !all.is_empty() {
        Some(all.remove(0))
    } else {
        None
    };

    let capsule_budget = DEFAULT_CAPSULE_TOKENS.min(max_tokens / 2);
    let capsule_text_budget = capsule_budget.saturating_sub(MESSAGE_OVERHEAD_TOKENS);
    let capsule_text = match task_state {
        Some(state) => Some(state.render_handoff_capsule(capsule_text_budget)),
        None => anchor.as_ref().map(Message::text_content),
    };
    let capsule = capsule_text
        .map(|text| fit_tokens(&text, capsule_text_budget))
        .filter(|text| !text.is_empty())
        .map(Message::user_text);

    let mut remaining = max_tokens;
    let mut out = Vec::new();
    if let Some(msg) = &capsule {
        remaining = remaining.saturating_sub(msg.estimated_tokens());
    }

    let mut tail: Vec<Message> = Vec::new();
    for msg in all.into_iter().rev() {
        let cost = msg.estimated_tokens();
        if cost > remaining {
            break;
        }
        remaining -= cost;
        tail.push(msg);
    }
    tail.reverse();
    let first_non_tool = tail
        .iter()
        .position(|m| m.role != Role::Tool)
        .unwrap_or(tail.len());
    tail.drain(..first_non_tool);

    out.extend(capsule);
    out.extend(tail);
    out
}

fn fit_tokens(text: &str, budget: usize) -> String {
    let mut cut = text.len().min(budget.saturating_mul(4));
    loop {
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut == 0 || estimate_tokens(&text[..cut]) <= budget {
            return text[..cut].to_string();
        }
        cut -= (cut / 10).max(1);
    }
}

fn new_fork_id(dir: &Path) -> String {
    loop {
        let hex = Uuid::new_v4().simple().to_string();
        let id = format!("{FORK_ID_PREFIX}{}", &hex[..FORK_ID_HEX_LEN]);
        if !dir.join(format!("{id}.jsonl")).exists() {
            return id;
        }
    }
}

fn is_fork_id(candidate: &str) -> bool {
    candidate
        .strip_prefix(FORK_ID_PREFIX)
        .is_some_and(|hex| {
            hex.len() == FORK_ID_HEX_LEN
                && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

fn marker_created_ms(path: &Path) -> Option<u64> {
    if let Ok(raw) = fs::read(path) {
        if let Ok(marker) = serde_json::from_slice::<EphemeralMarker>(&raw) {
            return Some(marker.created_ms);
        }
    }
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(since_epoch.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NodeKind;
    use crate::types::{ContentBlock, ToolCall, ToolResult};
    use tempfile::tempdir;

    fn filler(tag: &str) -> String {
        format!("{tag} {}", "word ".repeat(80))
    }

    fn seed_parent(dir: &Path, id: &str, count: usize) -> Vec<String> {
        let mut tree = SessionTree::open_or_create(dir, id).unwrap();
        let mut texts = Vec::new();
        for i in 0..count {
            let text = filler(&format!("m{i:03}"));
            let msg = if i % 2 == 0 {
                Message::user_text(text.clone())
            } else {
                Message::assistant_text(text.clone())
            };
            tree.append_message(msg).unwrap();
            texts.push(text);
        }
        texts
    }

    fn chain_messages(dir: &Path, id: &str) -> Vec<Message> {
        let tree = SessionTree::open_or_create(dir, id).unwrap();
        tree.active_chain()
            .into_iter()
            .filter_map(|n| match &n.payload {
                NodeKind::Message { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn snapshot(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
        (
            fs::read(path).unwrap(),
            fs::metadata(path).unwrap().modified().unwrap(),
        )
    }

    #[test]
    fn request_defaults_and_serde_shape() {
        let req = ForkRequest::new("s1");
        assert_eq!(req.context, ForkContextMode::Thin);
        assert_eq!(req.max_tokens, 4_000);
        assert!(!req.ephemeral);
        let decoded: ForkRequest = serde_json::from_str(r#"{"parent_session_id":"s1"}"#).unwrap();
        assert_eq!(decoded, req);
        let full: ForkRequest = serde_json::from_str(
            r#"{"parent_session_id":"s1","context":"full","max_tokens":9,"ephemeral":true}"#,
        )
        .unwrap();
        assert_eq!(full.context, ForkContextMode::Full);
        assert_eq!(full.max_tokens, 9);
        assert!(full.ephemeral);
        assert_eq!(DEFAULT_EPHEMERAL_MAX_AGE_SECS, 86_400);
    }

    #[test]
    fn fork_id_is_f_plus_12_lowercase_hex() {
        let dir = tempdir().unwrap();
        seed_parent(dir.path(), "p", 2);
        let res = fork_session(dir.path(), &ForkRequest::new("p"), None).unwrap();
        assert_eq!(res.session_id.len(), 14);
        assert!(is_fork_id(&res.session_id));
        assert!(validate_session_id(&res.session_id).is_ok());
        assert!(dir.path().join(format!("{}.jsonl", res.session_id)).exists());
        assert_eq!(res.parent, "p");
    }

    #[test]
    fn full_fork_copies_active_chain_only_and_preserves_hashes() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "p").unwrap();
        tree.append_message(Message::user_text("fix bug")).unwrap();
        tree.checkpoint("base").unwrap();
        tree.append_message(Message::assistant_text("bad idea")).unwrap();
        tree.rewind("base", "dead end").unwrap();
        tree.append_message(Message::assistant_text("good idea")).unwrap();
        assert_eq!(tree.branches().len(), 2);
        let parent_chain: Vec<_> = tree
            .active_chain()
            .iter()
            .map(|n| (n.id.clone(), n.prefix_hash))
            .collect();
        let head = tree.head().unwrap().to_string();
        drop(tree);

        let mut req = ForkRequest::new("p");
        req.context = ForkContextMode::Full;
        let res = fork_session(dir.path(), &req, None).unwrap();
        assert_eq!(res.at.as_deref(), Some(head.as_str()));
        assert_eq!(res.nodes, parent_chain.len());
        assert!(res.context_tokens > 0);

        let fork = SessionTree::open_or_create(dir.path(), &res.session_id).unwrap();
        let fork_chain: Vec<_> = fork
            .active_chain()
            .iter()
            .map(|n| (n.id.clone(), n.prefix_hash))
            .collect();
        assert_eq!(fork_chain, parent_chain);
        assert_eq!(fork.branches().len(), 1);
        assert_eq!(fork.head(), Some(head.as_str()));
    }

    #[test]
    fn thin_fork_uses_capsule_plus_recent_tail_within_budget() {
        let dir = tempdir().unwrap();
        let texts = seed_parent(dir.path(), "p", 60);
        let mut state = TaskState::new("t-1", "Ship fork");
        state.next_action = "run tests".into();

        let mut req = ForkRequest::new("p");
        req.max_tokens = 1_000;
        let res = fork_session(dir.path(), &req, Some(&state)).unwrap();
        assert!(res.context_tokens <= 1_000, "{}", res.context_tokens);
        assert!(res.nodes >= 2 && res.nodes < 60, "{}", res.nodes);

        let msgs = chain_messages(dir.path(), &res.session_id);
        assert_eq!(msgs.len(), res.nodes);
        assert!(msgs[0].text_content().starts_with("[TASK_STATE"));
        assert!(msgs[0].text_content().contains("goal: Ship fork"));
        assert_eq!(msgs.last().unwrap().text_content(), *texts.last().unwrap());
        let tail_start = 60 - (msgs.len() - 1);
        assert_eq!(msgs[1].text_content(), texts[tail_start]);
        let measured: usize = msgs.iter().map(Message::estimated_tokens).sum();
        assert_eq!(measured, res.context_tokens);
    }

    #[test]
    fn thin_fork_default_budget_is_4000_tokens() {
        let dir = tempdir().unwrap();
        seed_parent(dir.path(), "p", 200);
        let res = fork_session(dir.path(), &ForkRequest::new("p"), None).unwrap();
        assert!(res.context_tokens <= 4_000, "{}", res.context_tokens);
        assert!(res.context_tokens > 3_000, "{}", res.context_tokens);
    }

    #[test]
    fn thin_fork_without_task_state_reuses_compaction_summary_as_capsule() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "p").unwrap();
        for i in 0..8 {
            tree.append_message(Message::user_text(format!("turn {i}"))).unwrap();
        }
        tree.compact_active_chain(2, "[COMPACTED_CONTEXT]\ngoal: kept".to_string())
            .unwrap();
        tree.append_message(Message::assistant_text("after compaction")).unwrap();
        drop(tree);

        let res = fork_session(dir.path(), &ForkRequest::new("p"), None).unwrap();
        let msgs = chain_messages(dir.path(), &res.session_id);
        assert!(msgs[0].text_content().starts_with("[COMPACTED_CONTEXT]"));
        assert_eq!(
            msgs.iter()
                .filter(|m| m.text_content().starts_with("[COMPACTED_CONTEXT]"))
                .count(),
            1
        );
        assert_eq!(msgs.last().unwrap().text_content(), "after compaction");
    }

    #[test]
    fn thin_fork_never_starts_tail_with_orphan_tool_result() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "p").unwrap();
        tree.append_message(Message::user_text("run it")).unwrap();
        tree.append_message(Message::assistant_blocks(vec![ContentBlock::ToolUse(ToolCall {
            id: "c1".into(),
            name: "exec".into(),
            arguments: serde_json::json!({"cmd": "ls"}),
        })]))
        .unwrap();
        let results = Message::tool_results(vec![ToolResult {
            tool_call_id: "c1".into(),
            name: "exec".into(),
            output: "a b c".into(),
            is_error: false,
        }]);
        let done = Message::assistant_text("done");
        let budget = results.estimated_tokens() + done.estimated_tokens();
        tree.append_message(results).unwrap();
        tree.append_message(done).unwrap();
        drop(tree);

        let mut req = ForkRequest::new("p");
        req.max_tokens = budget;
        let res = fork_session(dir.path(), &req, None).unwrap();
        let msgs = chain_messages(dir.path(), &res.session_id);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text_content(), "done");
    }

    #[test]
    fn fork_is_read_only_on_parent_and_tolerates_half_written_tail() {
        let dir = tempdir().unwrap();
        seed_parent(dir.path(), "p", 6);
        let parent_path = dir.path().join("p.jsonl");
        let mut raw = fs::read(&parent_path).unwrap();
        raw.extend_from_slice(b"{\"op\":\"node\",\"id\":\"n0007-dead\",\"par");
        fs::write(&parent_path, &raw).unwrap();
        let before = snapshot(&parent_path);
        let held = SessionWriteLock::acquire(dir.path(), "p").unwrap();

        for context in [ForkContextMode::Full, ForkContextMode::Thin] {
            let mut req = ForkRequest::new("p");
            req.context = context;
            let res = fork_session(dir.path(), &req, None).unwrap();
            assert_eq!(res.nodes, 6);
            assert_eq!(snapshot(&parent_path), before);
            assert_eq!(chain_messages(dir.path(), &res.session_id).len(), 6);
        }
        drop(held);
        assert_eq!(snapshot(&parent_path), before);
    }

    #[test]
    fn fork_ignores_unterminated_but_parseable_tail_line() {
        let dir = tempdir().unwrap();
        seed_parent(dir.path(), "p", 3);
        let parent_path = dir.path().join("p.jsonl");
        let raw = fs::read(&parent_path).unwrap();
        fs::write(&parent_path, &raw[..raw.len() - 1]).unwrap();
        let mut req = ForkRequest::new("p");
        req.context = ForkContextMode::Full;
        let res = fork_session(dir.path(), &req, None).unwrap();
        assert_eq!(res.nodes, 2);
    }

    #[test]
    fn fork_of_missing_parent_errors_and_creates_nothing() {
        let dir = tempdir().unwrap();
        let err = fork_session(dir.path(), &ForkRequest::new("ghost"), None).unwrap_err();
        assert!(matches!(err, SessionError::Io(ref e) if e.kind() == std::io::ErrorKind::NotFound));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let bad = fork_session(dir.path(), &ForkRequest::new("../x"), None).unwrap_err();
        assert!(matches!(bad, SessionError::InvalidSessionId(_)));
    }

    #[test]
    fn write_lock_is_exclusive_typed_busy_and_released_on_drop() {
        let dir = tempdir().unwrap();
        let first = SessionWriteLock::acquire(dir.path(), "s1").unwrap();
        assert_eq!(first.session_id(), "s1");
        assert!(first.path().ends_with("s1.lock"));

        match SessionWriteLock::acquire(dir.path(), "s1") {
            Err(SessionError::LockBusy(busy)) => assert_eq!(busy.session_id, "s1"),
            other => panic!("expected LockBusy, got {other:?}"),
        }
        let other = SessionWriteLock::acquire(dir.path(), "s2").unwrap();
        drop(other);
        drop(first);
        let again = SessionWriteLock::acquire(dir.path(), "s1").unwrap();
        drop(again);
    }

    #[test]
    fn open_or_create_locked_blocks_second_writer() {
        let dir = tempdir().unwrap();
        let (mut tree, lock) = SessionTree::open_or_create_locked(dir.path(), "s1").unwrap();
        tree.append_message(Message::user_text("hi")).unwrap();
        let err = SessionTree::open_or_create_locked(dir.path(), "s1").err().unwrap();
        assert!(matches!(err, SessionError::LockBusy(_)));
        drop(lock);
        let (reopened, _lock) = SessionTree::open_or_create_locked(dir.path(), "s1").unwrap();
        assert_eq!(reopened.node_count(), 1);
    }

    #[test]
    fn sweep_removes_only_expired_ephemeral_forks() {
        let dir = tempdir().unwrap();
        seed_parent(dir.path(), "p", 4);
        let mut eph = ForkRequest::new("p");
        eph.ephemeral = true;
        let temp = fork_session(dir.path(), &eph, None).unwrap();
        let keep = fork_session(dir.path(), &ForkRequest::new("p"), None).unwrap();
        let temp_jsonl = dir.path().join(format!("{}.jsonl", temp.session_id));
        let temp_marker = dir.path().join(format!("{}.ephemeral", temp.session_id));
        let keep_jsonl = dir.path().join(format!("{}.jsonl", keep.session_id));
        assert!(temp_marker.exists());
        assert!(!dir.path().join(format!("{}.ephemeral", keep.session_id)).exists());

        assert_eq!(
            sweep_expired_ephemeral_forks(dir.path(), DEFAULT_EPHEMERAL_MAX_AGE_SECS).unwrap(),
            0
        );
        assert!(temp_jsonl.exists());

        let guard = SessionWriteLock::acquire(dir.path(), &temp.session_id).unwrap();
        assert_eq!(sweep_expired_ephemeral_forks(dir.path(), 0).unwrap(), 0);
        assert!(temp_jsonl.exists());
        drop(guard);

        assert_eq!(sweep_expired_ephemeral_forks(dir.path(), 0).unwrap(), 1);
        assert!(!temp_jsonl.exists());
        assert!(!temp_marker.exists());
        assert!(!dir.path().join(format!("{}.lock", temp.session_id)).exists());
        assert!(keep_jsonl.exists());
        assert!(dir.path().join("p.jsonl").exists());
        assert_eq!(sweep_expired_ephemeral_forks(dir.path(), 0).unwrap(), 0);
    }

    #[test]
    fn sweep_respects_marker_age_and_missing_dir() {
        let dir = tempdir().unwrap();
        assert_eq!(
            sweep_expired_ephemeral_forks(dir.path().join("none"), 0).unwrap(),
            0
        );
        let old = EphemeralMarker {
            parent: "p".into(),
            created_ms: now_ms() - 2 * 86_400_000,
        };
        fs::write(dir.path().join("f_0123456789ab.jsonl"), b"").unwrap();
        fs::write(
            dir.path().join("f_0123456789ab.ephemeral"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        fs::write(dir.path().join("notafork.ephemeral"), b"{}").unwrap();
        assert_eq!(
            sweep_expired_ephemeral_forks(dir.path(), DEFAULT_EPHEMERAL_MAX_AGE_SECS).unwrap(),
            1
        );
        assert!(!dir.path().join("f_0123456789ab.jsonl").exists());
        assert!(dir.path().join("notafork.ephemeral").exists());
    }
}
