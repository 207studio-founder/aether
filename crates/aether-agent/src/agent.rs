use crate::exit_hook::{ExitHook, ExitHookOutcome};
use crate::gearshift::{EffortMode, GearshiftController, ModelRoute, StepFeedback};
use crate::kv_cache::{KvCacheMonitor, PromptShape};
use aether_auth::BillingPolicy;
use aether_core::{
    auto_compact_conversation, build_prepared_compaction, build_prepared_compaction_with_handoff,
    builtin_tools, AttemptIdentity, CompactionPolicy, CompactionSnapshot, ContentBlock,
    ContextAssembler, Message, Meter, ModelPricing, PreparedCompaction, Role, ToolCall, ToolResult,
    Usage, SYSTEM_PROMPT,
};
use aether_exec::{
    format_job_completion, is_mutating_shell_cmd, CancelScope, ExecContext, SandboxPolicy,
    ToolExecutor, WorkspaceSnapshotter,
};
use aether_supervisor::collect_newly_completed_jobs;
use aether_wire::{CompletionRequest, StreamEvent, WireClient, WireError};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

pub const TURN_CANCELLED_ERR: &str = "turn cancelled";
pub const TURN_CANCEL_UNCONFIRMED_PREFIX: &str = "turn cancellation unconfirmed: ";
pub const TURN_LOOP_DETECTED_PREFIX: &str = "loop_detected";

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    ToolStart {
        name: String,
        id: String,
        arguments: serde_json::Value,
    },
    ToolEnd {
        name: String,
        id: String,
        is_error: bool,
        output: String,
    },
    MeterLine(String),
    Usage {
        provider: String,
        model: String,
        effort: Option<String>,
        route_reason: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        context_tokens: u64,
        cost_usd: f64,
    },
    TurnDone {
        final_text: String,
        turns: u64,
        meter_line: String,
    },
    Steered {
        text: String,
        count: usize,
    },
    ContextCompacted {
        before_tokens: usize,
        after_tokens: usize,
        compacted_count: usize,
    },
    LoopFallback {
        kind: String,
        stage: u8,
        summary: String,
    },
    DoneCheck {
        passed: bool,
        attempt: usize,
        summary: String,
    },
    StreamRetry {
        attempt: u64,
        max_retries: u64,
        wait_ms: u64,
        failover: bool,
        reason: String,
    },
    KvCacheMiss {
        step: u64,
        provider: String,
        model: String,
        reason: String,
        expected_cached: u64,
        actual_cached: u64,
        missed_tokens: u64,
        prev_cached: u64,
    },
    Error(String),
}

pub struct AgentConfig {
    pub provider: String,
    pub model: String,
    pub billing_policy: BillingPolicy,
    pub max_turns: Option<u64>,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub stream_idle_timeout_s: Option<Option<u64>>,
    pub system_prompt: Option<String>,
    pub turn_id: Option<String>,
    pub compaction_threshold_tokens: Option<usize>,
    pub compaction: CompactionPolicy,
}

pub struct AgentLoop {
    wire: Arc<WireClient>,
    executor: Arc<ToolExecutor>,
    assembler: ContextAssembler,
    meter: Meter,
    last_turn_usage: Usage,
    last_cancel_scope: CancelScope,
    identity: AttemptIdentity,
    task_state_path: Option<PathBuf>,
    bg_compaction: Option<tokio::task::JoinHandle<PreparedCompaction>>,
    last_compaction_step: u64,
    effort_mode: EffortMode,
    route_orient: Option<ModelRoute>,
    route_escalate: Option<ModelRoute>,
    route_counts: BTreeMap<String, usize>,
    exit_hook: ExitHook,
    done_check_receipts: usize,
    cow_rollback_enabled: bool,
    usage_log_path: Option<PathBuf>,
    critic: Option<(String, String)>,
    gearshift_counts: BTreeMap<String, usize>,
    branch_collapses: usize,
    contract_intercepts: usize,
    kv_cache_monitor: KvCacheMonitor,
}

impl AgentLoop {
    pub fn new(
        wire: Arc<WireClient>,
        exec_ctx: Arc<ExecContext>,
        identity: AttemptIdentity,
        task_state_path: Option<PathBuf>,
    ) -> Self {
        Self {
            wire,
            executor: Arc::new(ToolExecutor::new(exec_ctx)),
            assembler: ContextAssembler::new(),
            meter: Meter::new(ModelPricing::default()),
            last_turn_usage: Usage::default(),
            last_cancel_scope: CancelScope::NoSubprocess,
            identity,
            task_state_path,
            bg_compaction: None,
            last_compaction_step: 0,
            effort_mode: EffortMode::Fixed,
            route_orient: None,
            route_escalate: None,
            route_counts: BTreeMap::new(),
            exit_hook: ExitHook::disabled(),
            done_check_receipts: 0,
            cow_rollback_enabled: true,
            usage_log_path: None,
            critic: None,
            gearshift_counts: BTreeMap::new(),
            branch_collapses: 0,
            contract_intercepts: 0,
            kv_cache_monitor: KvCacheMonitor::new(),
        }
    }

    pub fn with_effort_mode(mut self, mode: EffortMode) -> Self {
        self.effort_mode = mode;
        self
    }

    pub fn with_route_overrides(
        mut self,
        orient: Option<ModelRoute>,
        escalate: Option<ModelRoute>,
    ) -> Self {
        self.route_orient = orient;
        self.route_escalate = escalate;
        self
    }

    pub fn route_counts(&self) -> &BTreeMap<String, usize> {
        &self.route_counts
    }

    pub fn with_exit_hook(mut self, hook: ExitHook) -> Self {
        self.exit_hook = hook;
        self
    }

    pub fn with_cow_rollback(mut self, enabled: bool) -> Self {
        self.cow_rollback_enabled = enabled;
        self
    }

    pub fn with_usage_log_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.usage_log_path = Some(path.into());
        self
    }

    pub fn with_critic(mut self, critic: Option<(String, String)>) -> Self {
        self.critic = critic;
        self
    }

    pub fn gearshift_counts(&self) -> &BTreeMap<String, usize> {
        &self.gearshift_counts
    }

    pub fn branch_collapses(&self) -> usize {
        self.branch_collapses
    }

    pub fn contract_intercepts(&self) -> usize {
        self.contract_intercepts
    }

    pub fn done_check_receipts(&self) -> usize {
        self.done_check_receipts
    }

    pub fn cache_misses(&self) -> usize {
        self.kv_cache_monitor.misses()
    }

    pub fn cache_missed_tokens(&self) -> u64 {
        self.kv_cache_monitor.missed_tokens()
    }

    pub fn executor(&self) -> &Arc<ToolExecutor> {
        &self.executor
    }

    pub fn meter(&self) -> &Meter {
        &self.meter
    }

    pub fn last_turn_usage(&self) -> Usage {
        self.last_turn_usage
    }

    pub fn last_cancel_scope(&self) -> CancelScope {
        self.last_cancel_scope
    }

    #[cfg(test)]
    pub async fn run_turn(
        &mut self,
        cfg: &AgentConfig,
        user_prompt: &str,
        events_tx: Option<mpsc::Sender<AgentEvent>>,
    ) -> Result<String, String> {
        self.run_turn_with_media(cfg, user_prompt, Vec::new(), events_tx)
            .await
    }

    pub async fn run_turn_with_media(
        &mut self,
        cfg: &AgentConfig,
        user_prompt: &str,
        media: Vec<(String, String)>,
        events_tx: Option<mpsc::Sender<AgentEvent>>,
    ) -> Result<String, String> {
        self.run_turn_cancellable(cfg, user_prompt, media, events_tx, None)
            .await
    }

    pub async fn run_turn_cancellable(
        &mut self,
        cfg: &AgentConfig,
        user_prompt: &str,
        media: Vec<(String, String)>,
        events_tx: Option<mpsc::Sender<AgentEvent>>,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<String, String> {
        self.run_turn_cancellable_with_steer(
            cfg,
            user_prompt,
            media,
            events_tx,
            cancel_rx,
            None,
        )
        .await
    }

    pub async fn run_turn_cancellable_with_steer(
        &mut self,
        cfg: &AgentConfig,
        user_prompt: &str,
        media: Vec<(String, String)>,
        events_tx: Option<mpsc::Sender<AgentEvent>>,
        mut cancel_rx: Option<watch::Receiver<bool>>,
        mut steer_rx: Option<mpsc::Receiver<String>>,
    ) -> Result<String, String> {
        if is_cancelled(&cancel_rx) {
            return Err(TURN_CANCELLED_ERR.to_string());
        }

        let base_turn_id = cfg
            .turn_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                let nodes = self.executor.context().tree.lock().unwrap().node_count();
                let short = Uuid::new_v4().simple().to_string();
                format!("t{nodes}-{}", &short[..8])
            });
        self.identity =
            AttemptIdentity::new(&self.identity.task_id, &self.identity.run_id, base_turn_id);
        self.last_turn_usage = Usage::default();
        self.last_cancel_scope = CancelScope::NoSubprocess;
        self.gearshift_counts.clear();
        self.route_counts.clear();
        self.branch_collapses = 0;
        self.contract_intercepts = 0;
        self.done_check_receipts = 0;

        {
            let ctx = self.executor.context();
            let mut tree = ctx.tree.lock().unwrap();
            let user_msg = if media.is_empty() {
                Message::user_text(user_prompt)
            } else {
                Message::user_with_media(user_prompt, media)
            };
            tree.append_message(user_msg)
                .map_err(|e| e.to_string())?;
            let mut st = ctx.task_state.lock().unwrap();
            st.latest_instruction = user_prompt.to_string();
        }

        let _cancel_guard = CancelGuard::install(self.executor.context(), cancel_rx.clone());
        let stream_idle_override = cfg
            .stream_idle_timeout_s
            .map(|opt| opt.map(|s| std::time::Duration::from_secs(s.max(1))));
        let effective_system = match cfg.system_prompt.as_deref().map(str::trim) {
            Some(extra) if !extra.is_empty() => format!("{SYSTEM_PROMPT}\n\n{extra}"),
            _ => SYSTEM_PROMPT.to_string(),
        };
        let tools = builtin_tools();
        let effective_max_turns = cfg.max_turns.filter(|&n| n > 0);
        let mut step = 1u64;
        let mut loop_guard = crate::loop_guard::LoopGuard::default();
        let base_route = ModelRoute {
            provider: cfg.provider.clone(),
            model: cfg.model.clone(),
            effort: cfg.reasoning_effort.clone(),
        };
        let mut gearshift = GearshiftController::new(cfg.reasoning_effort.clone(), self.effort_mode)
            .with_routes(
                base_route,
                self.route_orient.clone(),
                self.route_escalate.clone(),
            );
        let workspace_path = self.executor.context().gate.workspace().to_path_buf();
        let can_write_ws = self.executor.context().gate.policy() != SandboxPolicy::ReadOnly;
        let mut snapshotter = (self.cow_rollback_enabled && can_write_ws)
            .then(|| WorkspaceSnapshotter::new(&self.identity.task_id));
        let mut last_clean_checkpoint: Option<String> = None;
        let mut mutations_since_checkpoint = false;
        let mut any_mutation = false;
        let mut critic_ran = false;
        let mut last_feedback: Option<StepFeedback> = None;
        let mut seen_completed_jobs: std::collections::HashSet<String> = self
            .executor
            .context()
            .job_dir
            .as_deref()
            .map(|dir| {
                aether_supervisor::list_jobs(dir)
                    .into_iter()
                    .filter(|j| j.state.is_terminal())
                    .map(|j| j.id)
                    .collect()
            })
            .unwrap_or_default();

        loop {
            if step > 1 {
                if let Some(dir) = self.executor.context().job_dir.as_deref() {
                    let ready = collect_newly_completed_jobs(dir, &mut seen_completed_jobs);
                    if !ready.is_empty() {
                        let notices: Vec<String> =
                            ready.iter().map(format_job_completion).collect();
                        let mut tree = self.executor.context().tree.lock().unwrap();
                        tree.append_message(Message::user_text(format!(
                            "[async jobs completed]\n{}",
                            notices.join("\n\n")
                        )))
                        .map_err(|e| e.to_string())?;
                    }
                }
            }
            let step_route = gearshift.next_route(step, last_feedback.as_ref());
            let step_provider = step_route.provider;
            let step_model = step_route.model;
            let step_effort = step_route.effort;
            let step_route_reason = step_route.reason;
            self.gearshift_counts = gearshift.counts_by_effort();
            self.route_counts = gearshift.counts_by_route();
            if let Some(limit) = effective_max_turns {
                if step > limit {
                    self.record_cancelled_note(Some("[turn terminated: exceeded max_turns]"));
                    return Err(format!("exceeded max_turns ({limit})"));
                }
            }
            if is_cancelled(&cancel_rx) {
                self.record_cancelled_note(None);
                return Err(TURN_CANCELLED_ERR.to_string());
            }

            let turn_id = format!("{}:s{step}", self.identity.turn_id);
            self.executor
                .context()
                .set_turn_attempt(&turn_id, &self.identity.attempt_id);

            let compacted = if let Some(threshold) = cfg.compaction_threshold_tokens.filter(|&t| t > 0)
            {
                let ctx = self.executor.context();
                let st_snapshot = ctx.task_state.lock().unwrap().clone();
                let mut tree = ctx.tree.lock().unwrap();
                auto_compact_conversation(
                    &mut tree,
                    &effective_system,
                    Some(&st_snapshot),
                    threshold,
                    4,
                )
                .map_err(|e| e.to_string())?
            } else {
                None
            };
            if let Some(c) = compacted {
                self.last_compaction_step = step;
                self.kv_cache_monitor.reset_baseline();
                if let Some(tx) = &events_tx {
                    let _ = tx
                        .send(AgentEvent::ContextCompacted {
                            before_tokens: c.before_tokens,
                            after_tokens: c.after_tokens,
                            compacted_count: c.compacted_count,
                        })
                        .await;
                }
            }

            let mut assembled = {
                let ctx = self.executor.context();
                let tree = ctx.tree.lock().unwrap();
                self.assembler
                    .assemble_with_system(&tree, &effective_system)
            };

            if cfg.compaction.high_water_tokens > 0
                && step.saturating_sub(self.last_compaction_step)
                    >= cfg.compaction.min_turns_between_compactions
            {
                let before_tokens = assembled.estimated_tokens;
                if self.bg_compaction.as_ref().is_some_and(|h| h.is_finished())
                    && before_tokens >= cfg.compaction.pre_compact_tokens
                {
                    if let Some(handle) = self.bg_compaction.take() {
                        if let Ok(prepared) = handle.await {
                            if let Some(next_ctx) = self
                                .try_commit_prepared(
                                    prepared,
                                    before_tokens,
                                    &effective_system,
                                    &events_tx,
                                )
                                .await
                            {
                                assembled = next_ctx;
                                self.last_compaction_step = step;
                                self.kv_cache_monitor.reset_baseline();
                            }
                        }
                    }
                } else if self.bg_compaction.is_none()
                    && before_tokens >= cfg.compaction.pre_compact_tokens
                    && before_tokens < cfg.compaction.high_water_tokens
                    && assembled.messages.len() > cfg.compaction.keep_recent_messages + 2
                {
                    let ctx = self.executor.context();
                    let ts = ctx.task_state.lock().unwrap().clone();
                    let snap = ctx
                        .tree
                        .lock()
                        .unwrap()
                        .prepare_compaction_snapshot(cfg.compaction.keep_recent_messages, &ts);
                    if let Some(snapshot) = snap {
                        let wire = self.wire.clone();
                        let provider = cfg.provider.clone();
                        let model = cfg.model.clone();
                        let billing_policy = cfg.billing_policy;
                        let service_tier = cfg.service_tier.clone();
                        let cancel_rx_bg = cancel_rx.clone();
                        self.bg_compaction = Some(tokio::spawn(async move {
                            summarize_and_prepare_compaction(
                                wire,
                                provider,
                                model,
                                billing_policy,
                                service_tier,
                                snapshot,
                                cancel_rx_bg,
                            )
                            .await
                        }));
                    }
                } else if before_tokens >= cfg.compaction.high_water_tokens
                    && assembled.messages.len() > cfg.compaction.keep_recent_messages + 2
                {
                    let mut committed = false;
                    if let Some(handle) = self.bg_compaction.take() {
                        if let Ok(prepared) = handle.await {
                            if let Some(next_ctx) = self
                                .try_commit_prepared(
                                    prepared,
                                    before_tokens,
                                    &effective_system,
                                    &events_tx,
                                )
                                .await
                            {
                                assembled = next_ctx;
                                self.last_compaction_step = step;
                                self.kv_cache_monitor.reset_baseline();
                                committed = true;
                            }
                        }
                    }
                    if !committed {
                        if let Some(next_ctx) = self
                            .run_sync_compaction(
                                cfg,
                                cfg.compaction.keep_recent_messages,
                                before_tokens,
                                &effective_system,
                                &events_tx,
                                &cancel_rx,
                                true,
                            )
                            .await
                        {
                            assembled = next_ctx;
                            self.last_compaction_step = step;
                            self.kv_cache_monitor.reset_baseline();
                        }
                    }
                }
            }

            let mut emergency_compacted = false;
            let mut turn_text = String::new();
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            let mut ordered_blocks: Vec<ContentBlock> = Vec::new();
            let mut turn_usage = Usage::default();
            let mut stream_err: Option<String> = None;
            let acct_count = self
                .wire
                .account_count_for_billing(&step_provider, cfg.billing_policy)
                .max(1);
            let max_stream_retries = (acct_count as u64).saturating_add(2).clamp(3, 8);

            for stream_try in 0..=max_stream_retries {
                if is_cancelled(&cancel_rx) {
                    self.record_cancelled_note(None);
                    return Err(TURN_CANCELLED_ERR.to_string());
                }

                turn_text.clear();
                tool_calls.clear();
                ordered_blocks.clear();
                turn_usage = Usage::default();
                stream_err = None;
                let mut stream_wire_err: Option<WireError> = None;

                let cache_key = format!(
                    "aether:{}:e{}",
                    self.identity.task_id, assembled.compact_epoch
                );
                let req_shape = PromptShape::from_request(
                    &step_provider,
                    &step_model,
                    Some(&cache_key),
                    &assembled.system_prompt,
                    &tools,
                    &assembled.messages,
                );
                let req = CompletionRequest {
                    model: step_model.clone(),
                    system_prompt: assembled.system_prompt.clone(),
                    messages: assembled.messages.clone(),
                    tools: tools.clone(),
                    cache_anchor_index: assembled.cache_anchor_index,
                    cache_breakpoint_index: assembled.cache_breakpoint_index,
                    max_tokens: cfg.max_tokens,
                    reasoning_effort: step_effort.clone(),
                    prompt_cache_key: Some(cache_key),
                    service_tier: cfg.service_tier.clone(),
                };
                self.kv_cache_monitor.begin_request(req_shape);

                let stream_res = self
                    .wire
                    .stream_completion_with_billing(
                        &step_provider,
                        req,
                        cfg.billing_policy,
                        stream_idle_override,
                        cancel_rx.clone(),
                    )
                    .await;

                let mut rx = match stream_res {
                    Ok(rx) => rx,
                    Err(e) => {
                        if e.is_context_overflow() && !emergency_compacted {
                            emergency_compacted = true;
                            if let Some(next_ctx) = self
                                .run_sync_compaction(
                                    cfg,
                                    cfg.compaction.keep_recent_messages.max(2),
                                    assembled.estimated_tokens,
                                    &effective_system,
                                    &events_tx,
                                    &cancel_rx,
                                    false,
                                )
                                .await
                            {
                                assembled = next_ctx;
                                self.last_compaction_step = step;
                                self.kv_cache_monitor.reset_baseline();
                                continue;
                            }
                        }
                        if matches!(e, WireError::Cancelled) {
                            self.record_cancelled_note(None);
                            return Err(TURN_CANCELLED_ERR.to_string());
                        }
                        let msg = e.to_string();
                        self.identity = self.identity.next_attempt();
                        self.executor
                            .context()
                            .set_turn_attempt(&turn_id, &self.identity.attempt_id);
                        stream_err = Some(msg);
                        break;
                    }
                };

                loop {
                    let ev_opt = rx.recv().await;
                    let Some(ev_res) = ev_opt else { break };
                    match ev_res {
                        Ok(StreamEvent::TextDelta(d)) => {
                            turn_text.push_str(&d);
                            if let Some(ContentBlock::Text { text }) = ordered_blocks.last_mut() {
                                text.push_str(&d);
                            } else if !d.is_empty() {
                                ordered_blocks.push(ContentBlock::Text { text: d.clone() });
                            }
                            if let Some(tx) = &events_tx {
                                let _ = tx.send(AgentEvent::TextDelta(d)).await;
                            }
                        }
                        Ok(StreamEvent::Reasoning(mut r)) => {
                            if r.model.is_none() {
                                r.model = Some(step_model.clone());
                            }
                            ordered_blocks.push(ContentBlock::Reasoning(r));
                        }
                        Ok(StreamEvent::ToolCall(tc)) => {
                            tool_calls.push(tc.clone());
                            ordered_blocks.push(ContentBlock::ToolUse(tc));
                        }
                        Ok(StreamEvent::Usage(u)) => {
                            turn_usage = u;
                        }
                        Ok(StreamEvent::Done) => break,
                        Err(WireError::Cancelled) => {
                            self.record_cancelled_note(None);
                            return Err(TURN_CANCELLED_ERR.to_string());
                        }
                        Err(e) => {
                            stream_wire_err = Some(e);
                            break;
                        }
                    }
                }

                if let Some(err) = stream_wire_err.take() {
                    let msg = err.to_string();
                    if err.is_retryable_mid_stream()
                        && !is_cancelled(&cancel_rx)
                        && tool_calls.is_empty()
                        && stream_try < max_stream_retries
                    {
                        let healthy_accounts = self
                            .wire
                            .healthy_account_count_for_billing(&step_provider, cfg.billing_policy);
                        let min_cooldown = self
                            .wire
                            .min_cooldown_remaining_for_billing(&step_provider, cfg.billing_policy);
                        if let Some(plan) = plan_stream_retry(
                            stream_try,
                            &err,
                            acct_count,
                            healthy_accounts,
                            min_cooldown,
                        ) {
                            if let Some(tx) = &events_tx {
                                let _ = tx
                                    .send(AgentEvent::StreamRetry {
                                        attempt: stream_try + 1,
                                        max_retries: max_stream_retries,
                                        wait_ms: plan.wait.as_millis() as u64,
                                        failover: plan.failover,
                                        reason: truncate_chars(&msg, 240),
                                    })
                                    .await;
                            }
                            self.identity = self.identity.next_attempt();
                            self.executor
                                .context()
                                .set_turn_attempt(&turn_id, &self.identity.attempt_id);
                            if !plan.wait.is_zero() {
                                tokio::select! {
                                    _ = wait_cancelled(&mut cancel_rx) => {
                                        self.record_cancelled_note(None);
                                        return Err(TURN_CANCELLED_ERR.to_string());
                                    }
                                    _ = tokio::time::sleep(plan.wait) => {}
                                }
                            }
                            continue;
                        }
                    }
                    stream_err = Some(msg);
                }
                break;
            }

            if let Some(msg) = stream_err {
                self.record_cancelled_note(Some(&format!("[turn error: {msg}]")));
                if let Some(tx) = &events_tx {
                    let _ = tx.send(AgentEvent::Error(msg.clone())).await;
                }
                return Err(msg);
            }

            self.meter
                .record_turn(assembled.estimated_tokens as u64, turn_usage);
            self.last_turn_usage.add_assign(turn_usage);
            if let Some(miss) = self.kv_cache_monitor.finish_request(step, turn_usage) {
                if let Some(tx) = &events_tx {
                    let _ = tx
                        .send(AgentEvent::KvCacheMiss {
                            step: miss.step,
                            provider: miss.provider,
                            model: miss.model,
                            reason: miss.reason.as_str().to_string(),
                            expected_cached: miss.expected_cached,
                            actual_cached: miss.actual_cached,
                            missed_tokens: miss.missed_tokens,
                            prev_cached: miss.prev_cached,
                        })
                        .await;
                }
            }
            if let Some(ref log_path) = self.usage_log_path {
                append_usage_jsonl(
                    log_path,
                    step,
                    &step_provider,
                    &step_model,
                    turn_usage,
                    step_effort.as_deref(),
                    step_route_reason,
                );
            }
            let meter_line = self.meter.format_line();
            if let Some(tx) = &events_tx {
                let _ = tx.send(AgentEvent::MeterLine(meter_line.clone())).await;
                let _ = tx
                    .send(AgentEvent::Usage {
                        provider: step_provider.clone(),
                        model: step_model.clone(),
                        effort: step_effort.clone(),
                        route_reason: step_route_reason.to_string(),
                        input_tokens: turn_usage.input_tokens,
                        output_tokens: turn_usage.output_tokens,
                        cache_read_tokens: turn_usage.cache_read_tokens,
                        cache_write_tokens: turn_usage.cache_write_tokens,
                        context_tokens: assembled.estimated_tokens as u64,
                        cost_usd: self.meter.estimated_cost_usd(),
                    })
                    .await;
            }

            let assistant_blocks = ordered_blocks;

            if tool_calls.is_empty() {
                if !assistant_blocks.is_empty() {
                    let mut tree = self.executor.context().tree.lock().unwrap();
                    tree.append_message(Message::assistant_blocks(assistant_blocks))
                        .map_err(|e| e.to_string())?;
                }
                if !is_cancelled(&cancel_rx)
                    && effective_max_turns.is_none_or(|limit| step < limit)
                {
                    if let Some((steer_text, count)) = drain_queued_steers(&mut steer_rx) {
                        {
                            let ctx = self.executor.context();
                            let mut tree = ctx.tree.lock().unwrap();
                            tree.append_message(Message::user_text(format!(
                                "[user steer]\n{steer_text}"
                            )))
                            .map_err(|e| e.to_string())?;
                            let mut st = ctx.task_state.lock().unwrap();
                            st.latest_instruction = steer_text.clone();
                        }
                        self.persist_task_state();
                        loop_guard.reset();
                        last_feedback = None;
                        if let Some(tx) = &events_tx {
                            let _ = tx
                                .send(AgentEvent::Steered {
                                    text: steer_text,
                                    count,
                                })
                                .await;
                        }
                        step += 1;
                        continue;
                    }
                    if self.exit_hook.is_enabled() {
                        match self.exit_hook.evaluate(self.executor.context()).await {
                            ExitHookOutcome::Pass {
                                receipts,
                                state_hash,
                            } => {
                                self.done_check_receipts = receipts.len();
                                self.contract_intercepts = self.exit_hook.intercepts();
                                if let Some(tx) = &events_tx {
                                    let short = &state_hash[..state_hash.len().min(12)];
                                    let _ = tx
                                        .send(AgentEvent::DoneCheck {
                                            passed: true,
                                            attempt: self.exit_hook.intercepts(),
                                            summary: format!(
                                                "passed ({} checks, state={short})",
                                                receipts.len()
                                            ),
                                        })
                                        .await;
                                }
                            }
                            ExitHookOutcome::Retry {
                                feedback,
                                attempt,
                                max_retries,
                                failed,
                            } => {
                                self.contract_intercepts = self.exit_hook.intercepts();
                                let brief = failed
                                    .iter()
                                    .map(|f| format!("{}(exit={})", f.check_id, f.exit_code))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                if let Some(tx) = &events_tx {
                                    let _ = tx
                                        .send(AgentEvent::DoneCheck {
                                            passed: false,
                                            attempt,
                                            summary: format!("failed {attempt}/{max_retries}: {brief}"),
                                        })
                                        .await;
                                }
                                {
                                    let mut tree = self.executor.context().tree.lock().unwrap();
                                    tree.append_message(Message::user_text(feedback))
                                        .map_err(|e| e.to_string())?;
                                }
                                self.persist_task_state();
                                last_feedback = Some(StepFeedback {
                                    contract_intercept: true,
                                    ..Default::default()
                                });
                                step += 1;
                                continue;
                            }
                            ExitHookOutcome::Exhausted { reason, .. } => {
                                self.contract_intercepts = self.exit_hook.intercepts();
                                let msg = format!("done_check_failed: {reason}");
                                if let Some(tx) = &events_tx {
                                    let _ = tx
                                        .send(AgentEvent::DoneCheck {
                                            passed: false,
                                            attempt: self.exit_hook.intercepts(),
                                            summary: reason.clone(),
                                        })
                                        .await;
                                    let _ = tx.send(AgentEvent::Error(msg.clone())).await;
                                }
                                self.persist_task_state();
                                return Err(msg);
                            }
                        }
                    }
                    if !critic_ran && any_mutation {
                        if let Some((critic_provider, critic_model)) = self.critic.as_ref() {
                            critic_ran = true;
                            if let Some(critique) = run_critic_check(
                                &self.wire,
                                critic_provider,
                                critic_model,
                                cfg.billing_policy,
                                cfg.service_tier.clone(),
                                user_prompt,
                                &turn_text,
                                cancel_rx.clone(),
                            )
                            .await
                            {
                                if !critique.to_ascii_uppercase().starts_with("PASS") {
                                    let msg = format!(
                                        "[critic review] {critique}\nFix any concrete issue above and re-verify before answering."
                                    );
                                    {
                                        let mut tree = self.executor.context().tree.lock().unwrap();
                                        tree.append_message(Message::user_text(msg))
                                            .map_err(|e| e.to_string())?;
                                    }
                                    self.persist_task_state();
                                    last_feedback = Some(StepFeedback {
                                        has_error: true,
                                        ..Default::default()
                                    });
                                    step += 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
                if !is_cancelled(&cancel_rx)
                    && self.exit_hook.is_enabled()
                    && effective_max_turns.is_some_and(|limit| step >= limit)
                {
                    match self.exit_hook.evaluate(self.executor.context()).await {
                        ExitHookOutcome::Pass {
                            receipts,
                            state_hash,
                        } => {
                            self.done_check_receipts = receipts.len();
                            self.contract_intercepts = self.exit_hook.intercepts();
                            if let Some(tx) = &events_tx {
                                let short = &state_hash[..state_hash.len().min(12)];
                                let _ = tx
                                    .send(AgentEvent::DoneCheck {
                                        passed: true,
                                        attempt: self.exit_hook.intercepts(),
                                        summary: format!(
                                            "passed ({} checks, state={short})",
                                            receipts.len()
                                        ),
                                    })
                                    .await;
                            }
                        }
                        ExitHookOutcome::Retry { failed, .. }
                        | ExitHookOutcome::Exhausted { failed, .. } => {
                            self.contract_intercepts = self.exit_hook.intercepts();
                            let brief = failed
                                .iter()
                                .map(|f| format!("{} (`{}` exit={})", f.check_id, f.cmd, f.exit_code))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let msg = format!(
                                "done_check_failed: max_turns reached before checks passed ({brief})"
                            );
                            if let Some(tx) = &events_tx {
                                let _ = tx.send(AgentEvent::Error(msg.clone())).await;
                            }
                            self.persist_task_state();
                            return Err(msg);
                        }
                    }
                }
                self.contract_intercepts = self.exit_hook.intercepts();
                self.persist_task_state();
                if let Some(tx) = &events_tx {
                    let _ = tx
                        .send(AgentEvent::TurnDone {
                            final_text: turn_text.clone(),
                            turns: self.meter.turns,
                            meter_line,
                        })
                        .await;
                }
                return Ok(turn_text);
            }

            if let Some(tx) = &events_tx {
                for tc in &tool_calls {
                    let _ = tx
                        .send(AgentEvent::ToolStart {
                            name: tc.name.clone(),
                            id: tc.id.clone(),
                            arguments: tc.arguments.clone(),
                        })
                        .await;
                }
            }

            let batch_has_mutation = tool_calls.iter().any(|tc| match tc.name.as_str() {
                "exec" | "sh" => tc
                    .arguments
                    .get("cmd")
                    .and_then(|v| v.as_str())
                    .is_some_and(is_mutating_shell_cmd),
                "patch" | "edit" | "write" => true,
                _ => false,
            });
            if batch_has_mutation {
                any_mutation = true;
                if let Some(snap) = snapshotter.as_mut() {
                    if last_clean_checkpoint.is_none() {
                        let label = format!("cp_pre_mut_{step}");
                        if snap.capture(&workspace_path, &label).unwrap_or(false) {
                            let mut tree = self.executor.context().tree.lock().unwrap();
                            if tree.checkpoint(&label).is_ok() {
                                last_clean_checkpoint = Some(label);
                            }
                        }
                    }
                }
                mutations_since_checkpoint = true;
            }

            let batch = self
                .executor
                .execute_batch_cancellable(tool_calls.clone(), cancel_rx.clone())
                .await;

            if let Some(tx) = &events_tx {
                for r in &batch.results {
                    let _ = tx
                        .send(AgentEvent::ToolEnd {
                            name: r.name.clone(),
                            id: r.tool_call_id.clone(),
                            is_error: r.is_error,
                            output: r.output.clone(),
                        })
                        .await;
                }
            }

            let mut normalized_results: Vec<ToolResult> = Vec::with_capacity(tool_calls.len());
            for (idx, tc) in tool_calls.iter().enumerate() {
                if let Some(res) = batch.results.get(idx) {
                    normalized_results.push(res.clone());
                } else {
                    normalized_results.push(ToolResult {
                        tool_call_id: tc.id.clone(),
                        name: tc.name.clone(),
                        output: "tool execution interrupted".into(),
                        is_error: true,
                    });
                }
            }

            {
                let mut tree = self.executor.context().tree.lock().unwrap();
                tree.append_message(Message::assistant_blocks(assistant_blocks))
                    .map_err(|e| e.to_string())?;
                tree.append_message(Message::tool_results(normalized_results.clone()))
                    .map_err(|e| e.to_string())?;
            }
            self.persist_task_state();

            let mut step_fb = StepFeedback {
                prev_output_tokens: turn_usage.output_tokens,
                ..Default::default()
            };
            let mut saw_verify = false;
            for (tc, res) in tool_calls.iter().zip(normalized_results.iter()) {
                if res.is_error {
                    step_fb.has_error = true;
                }
                let cmd_opt = tc.arguments.get("cmd").and_then(|v| v.as_str());
                if matches!(tc.name.as_str(), "exec" | "sh") {
                    if let Some(cmd) = cmd_opt {
                        if !is_mutating_shell_cmd(cmd) && any_mutation {
                            saw_verify = true;
                            if res.is_error {
                                step_fb.is_test_failure = true;
                            }
                        }
                    }
                }
            }
            if saw_verify && !step_fb.has_error && mutations_since_checkpoint {
                if let Some(snap) = snapshotter.as_mut() {
                    let label = format!("cp_verified_{step}");
                    if snap.capture(&workspace_path, &label).unwrap_or(false) {
                        let mut tree = self.executor.context().tree.lock().unwrap();
                        if tree.checkpoint(&label).is_ok() {
                            last_clean_checkpoint = Some(label);
                            mutations_since_checkpoint = false;
                        }
                    }
                }
            }

            if batch.cancelled || is_cancelled(&cancel_rx) {
                self.last_cancel_scope = batch.termination_scope;
                if batch.termination_confirmed {
                    return Err(TURN_CANCELLED_ERR.to_string());
                }
                let detail = if batch.unconfirmed_reasons.is_empty() {
                    "tool termination could not be verified".to_string()
                } else {
                    batch.unconfirmed_reasons.join("; ")
                };
                let msg = format!("{TURN_CANCEL_UNCONFIRMED_PREFIX}{detail}");
                if let Some(tx) = &events_tx {
                    let _ = tx.send(AgentEvent::Error(msg.clone())).await;
                }
                return Err(msg);
            }

            if let Some((steer_text, count)) = drain_queued_steers(&mut steer_rx) {
                {
                    let ctx = self.executor.context();
                    let mut tree = ctx.tree.lock().unwrap();
                    tree.append_message(Message::user_text(format!("[user steer]\n{steer_text}")))
                        .map_err(|e| e.to_string())?;
                    let mut st = ctx.task_state.lock().unwrap();
                    st.latest_instruction = steer_text.clone();
                }
                loop_guard.reset();
                last_feedback = None;
                self.persist_task_state();
                if let Some(tx) = &events_tx {
                    let _ = tx
                        .send(AgentEvent::Steered {
                            text: steer_text,
                            count,
                        })
                        .await;
                }
            } else {
                match loop_guard.record_step(&tool_calls, &normalized_results) {
                    crate::loop_guard::LoopDecision::Continue => {}
                    crate::loop_guard::LoopDecision::FallbackNudge {
                        kind,
                        summary,
                        instruction,
                    } => {
                        let mut collapsed_note: Option<String> = None;
                        if mutations_since_checkpoint {
                            if let (Some(snap), Some(cp_label)) =
                                (snapshotter.as_ref(), last_clean_checkpoint.as_ref())
                            {
                                if snap.restore(&workspace_path, cp_label).is_ok() {
                                    let mut tree = self.executor.context().tree.lock().unwrap();
                                    if tree
                                        .rewind(
                                            cp_label,
                                            format!(
                                                "branch collapsed after {}: {}",
                                                kind.as_str(),
                                                summary
                                            ),
                                        )
                                        .is_ok()
                                    {
                                        self.branch_collapses += 1;
                                        self.kv_cache_monitor.reset_baseline();
                                        mutations_since_checkpoint = false;
                                        collapsed_note = Some(format!(
                                            "[branch collapsed to verified checkpoint `{cp_label}`]"
                                        ));
                                    }
                                }
                            }
                        }
                        let msg_text = match collapsed_note {
                            Some(prefix) => format!("[loop guard fallback] {prefix}\n{instruction}"),
                            None => instruction,
                        };
                        {
                            let mut tree = self.executor.context().tree.lock().unwrap();
                            tree.append_message(Message::user_text(msg_text))
                                .map_err(|e| e.to_string())?;
                        }
                        step_fb.loop_or_rollback = true;
                        self.persist_task_state();
                        if let Some(tx) = &events_tx {
                            let _ = tx
                                .send(AgentEvent::LoopFallback {
                                    kind: kind.as_str().to_string(),
                                    stage: 1,
                                    summary,
                                })
                                .await;
                        }
                    }
                    crate::loop_guard::LoopDecision::Abort { kind, summary } => {
                        let msg = format!(
                            "{TURN_LOOP_DETECTED_PREFIX} ({}): {summary}",
                            kind.as_str()
                        );
                        self.record_cancelled_note(Some(&format!("[turn stopped: {msg}]")));
                        if let Some(tx) = &events_tx {
                            let _ = tx
                                .send(AgentEvent::LoopFallback {
                                    kind: kind.as_str().to_string(),
                                    stage: 2,
                                    summary,
                                })
                                .await;
                            let _ = tx.send(AgentEvent::Error(msg.clone())).await;
                        }
                        return Err(msg);
                    }
                }
                last_feedback = Some(step_fb);
            }
            step += 1;
        }
    }

    async fn try_commit_prepared(
        &mut self,
        prepared: PreparedCompaction,
        before_tokens: usize,
        system_prompt: &str,
        events_tx: &Option<mpsc::Sender<AgentEvent>>,
    ) -> Option<aether_core::AssembledContext> {
        let ctx = self.executor.context();
        let conflict_count = ctx.task_state.lock().unwrap().active_conflicts.len();
        let report = {
            let mut tree = ctx.tree.lock().unwrap();
            tree.commit_prepared_compaction(prepared, conflict_count)
                .ok()??
        };
        let next_ctx = {
            let tree = ctx.tree.lock().unwrap();
            self.assembler.assemble_with_system(&tree, system_prompt)
        };
        if let Some(tx) = events_tx {
            let _ = tx
                .send(AgentEvent::ContextCompacted {
                    before_tokens,
                    after_tokens: next_ctx.estimated_tokens,
                    compacted_count: report.dropped_nodes,
                })
                .await;
        }
        Some(next_ctx)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_sync_compaction(
        &mut self,
        cfg: &AgentConfig,
        keep_recent: usize,
        before_tokens: usize,
        system_prompt: &str,
        events_tx: &Option<mpsc::Sender<AgentEvent>>,
        cancel_rx: &Option<watch::Receiver<bool>>,
        use_model_handoff: bool,
    ) -> Option<aether_core::AssembledContext> {
        let ctx = self.executor.context();
        let ts = ctx.task_state.lock().unwrap().clone();
        let snap = ctx
            .tree
            .lock()
            .unwrap()
            .prepare_compaction_snapshot(keep_recent, &ts)?;
        let prepared = if use_model_handoff {
            summarize_and_prepare_compaction(
                self.wire.clone(),
                cfg.provider.clone(),
                cfg.model.clone(),
                cfg.billing_policy,
                cfg.service_tier.clone(),
                snap,
                cancel_rx.clone(),
            )
            .await
        } else {
            build_prepared_compaction(snap)
        };
        self.try_commit_prepared(prepared, before_tokens, system_prompt, events_tx)
            .await
    }

    fn record_cancelled_note(&self, note: Option<&str>) {
        let msg = note.unwrap_or("[turn cancelled before completion]");
        {
            let mut tree = self.executor.context().tree.lock().unwrap();
            let _ = tree.append_message(Message::assistant_text(msg));
        }
        self.persist_task_state();
    }

    fn persist_task_state(&self) {
        if let Some(path) = &self.task_state_path {
            let mut st = self.executor.context().task_state.lock().unwrap();
            if let Ok(merged) = st.save_locked_merge(path) {
                *st = merged;
            }
        }
    }
}

fn build_compaction_digest(snapshot: &CompactionSnapshot) -> String {
    const MAX_DIGEST_CHARS: usize = 24_000;
    let mut prior_compacted = Vec::new();
    let mut tail_entries = Vec::new();
    for msg in &snapshot.dropped_messages {
        let role_label = match msg.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
            Role::System => "SYSTEM",
        };
        let mut parts = Vec::new();
        for b in &msg.blocks {
            match b {
                ContentBlock::Text { text } => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        if msg.role == Role::User && trimmed.starts_with("[COMPACTED_CONTEXT]") {
                            prior_compacted.push(trimmed.chars().take(4000).collect::<String>());
                            continue;
                        }
                        parts.push(trimmed.chars().take(600).collect::<String>());
                    }
                }
                ContentBlock::ToolUse(tc) => {
                    let args = serde_json::to_string(&tc.arguments).unwrap_or_default();
                    let short: String = args.chars().take(240).collect();
                    parts.push(format!("call {}({short})", tc.name));
                }
                ContentBlock::ToolResult(tr) => {
                    let short: String = tr.output.trim().chars().take(280).collect();
                    let status = if tr.is_error { "ERR" } else { "OK" };
                    parts.push(format!("result {}[{status}]: {short}", tr.name));
                }
                ContentBlock::Media { mime_type, .. } => {
                    parts.push(format!("[media:{mime_type}]"));
                }
                ContentBlock::Reasoning(_) => {}
            }
        }
        if !parts.is_empty() {
            tail_entries.push(format!("[{role_label}] {}", parts.join(" | ")));
        }
    }

    let mut out = String::new();
    let capsule = snapshot.task_state.render_handoff_capsule(1800);
    out.push_str(&capsule);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if let Some(last_prior) = prior_compacted.last() {
        out.push_str("\n[PRIOR_COMPACTED]\n");
        out.push_str(last_prior);
        out.push('\n');
    }
    let remaining_budget = MAX_DIGEST_CHARS.saturating_sub(out.len() + 32);
    let mut kept_tail = Vec::new();
    let mut used = 0usize;
    for entry in tail_entries.iter().rev() {
        let len = entry.len() + 1;
        if !kept_tail.is_empty() && used + len > remaining_budget {
            break;
        }
        used += len;
        kept_tail.push(entry.as_str());
    }
    kept_tail.reverse();
    if !kept_tail.is_empty() {
        out.push_str("\n[DROPPED_STEPS]\n");
        for line in kept_tail {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

async fn request_compaction_handoff(
    wire: &WireClient,
    provider: &str,
    model: &str,
    billing_policy: BillingPolicy,
    service_tier: Option<String>,
    snapshot: &CompactionSnapshot,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Option<String> {
    if is_cancelled(&cancel_rx) || snapshot.dropped_messages.is_empty() {
        return None;
    }
    let digest = build_compaction_digest(snapshot);
    let req = CompletionRequest {
        model: model.to_string(),
        system_prompt: "Write a concise working-memory handoff note in plain bullets covering: (1) inspected files and exact line ranges already read (do not re-read), (2) confirmed findings and decisions, (3) files already edited, and (4) the immediate next concrete step.".to_string(),
        messages: vec![Message::user_text(digest)],
        tools: Vec::new(),
        cache_anchor_index: None,
        cache_breakpoint_index: None,
        max_tokens: Some(1500),
        reasoning_effort: None,
        prompt_cache_key: None,
        service_tier,
    };
    let timeout = Duration::from_secs(45);
    let text = tokio::time::timeout(timeout, async {
        let mut rx = wire
            .stream_completion_with_billing(
                provider,
                req,
                billing_policy,
                Some(Some(timeout)),
                cancel_rx,
            )
            .await
            .ok()?;
        let mut collected = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                Ok(StreamEvent::TextDelta(delta)) => {
                    collected.push_str(&delta);
                    if collected.len() >= 12_000 {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        let trimmed = collected.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    })
    .await
    .ok()??;
    Some(text)
}

async fn summarize_and_prepare_compaction(
    wire: Arc<WireClient>,
    provider: String,
    model: String,
    billing_policy: BillingPolicy,
    service_tier: Option<String>,
    snapshot: CompactionSnapshot,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> PreparedCompaction {
    let handoff = request_compaction_handoff(
        &wire,
        &provider,
        &model,
        billing_policy,
        service_tier,
        &snapshot,
        cancel_rx,
    )
    .await;
    build_prepared_compaction_with_handoff(snapshot, handoff.as_deref())
}

fn drain_queued_steers(steer_rx: &mut Option<mpsc::Receiver<String>>) -> Option<(String, usize)> {
    let rx = steer_rx.as_mut()?;
    let mut items = Vec::new();
    while let Ok(raw) = rx.try_recv() {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            items.push(trimmed.to_string());
        }
    }
    if items.is_empty() {
        None
    } else {
        let count = items.len();
        Some((items.join("\n"), count))
    }
}

fn is_cancelled(cancel_rx: &Option<watch::Receiver<bool>>) -> bool {
    cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
}

struct CancelGuard {
    ctx: Arc<ExecContext>,
}

impl CancelGuard {
    fn install(ctx: &Arc<ExecContext>, cancel: Option<watch::Receiver<bool>>) -> Self {
        ctx.set_cancel_rx(cancel);
        Self { ctx: ctx.clone() }
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.ctx.set_cancel_rx(None);
    }
}

async fn wait_cancelled(cancel_rx: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = cancel_rx.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
            return;
        }
    }
}

fn append_usage_jsonl(
    path: &Path,
    step: u64,
    provider: &str,
    model: &str,
    usage: Usage,
    effort: Option<&str>,
    route_reason: &str,
) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = serde_json::json!({
        "step": step,
        "provider": provider,
        "model": model,
        "effort": effort,
        "route_reason": route_reason,
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_write_tokens": usage.cache_write_tokens
    })
    .to_string();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_critic_check(
    wire: &WireClient,
    provider: &str,
    model: &str,
    billing_policy: BillingPolicy,
    service_tier: Option<String>,
    user_prompt: &str,
    final_answer: &str,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Option<String> {
    if is_cancelled(&cancel_rx) {
        return None;
    }
    let body = format!(
        "Goal:\n{}\n\nAgent answer:\n{}",
        user_prompt.chars().take(4000).collect::<String>(),
        final_answer.chars().take(4000).collect::<String>(),
    );
    let req = CompletionRequest {
        model: model.to_string(),
        system_prompt: "You are a strict verification critic. Reply with PASS if the agent completed the goal and observed verification, or FAIL: <concise reason>.".to_string(),
        messages: vec![Message::user_text(body)],
        tools: Vec::new(),
        cache_anchor_index: None,
        cache_breakpoint_index: None,
        max_tokens: Some(300),
        reasoning_effort: None,
        prompt_cache_key: None,
        service_tier,
    };
    let timeout = Duration::from_secs(30);
    let text = tokio::time::timeout(timeout, async {
        let mut rx = wire
            .stream_completion_with_billing(
                provider,
                req,
                billing_policy,
                Some(Some(timeout)),
                cancel_rx,
            )
            .await
            .ok()?;
        let mut out = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                Ok(StreamEvent::TextDelta(delta)) => {
                    out.push_str(&delta);
                    if out.len() >= 1500 {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        let trimmed = out.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    })
    .await
    .ok()??;
    Some(text)
}

pub(crate) const MAX_STREAM_RETRY_WAIT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamRetryPlan {
    pub wait: Duration,
    pub failover: bool,
}

pub(crate) fn stream_backoff_delay(stream_try: u64) -> Duration {
    let shift = (stream_try as u32).min(4);
    Duration::from_millis(1500u64.saturating_mul(1u64 << shift)).min(Duration::from_secs(30))
}

pub(crate) fn plan_stream_retry(
    stream_try: u64,
    err: &WireError,
    acct_count: usize,
    healthy_accounts: usize,
    min_cooldown: Option<Duration>,
) -> Option<StreamRetryPlan> {
    if acct_count > 1 && err.is_account_overload_or_rate_limit() {
        if healthy_accounts > 0 {
            return Some(StreamRetryPlan {
                wait: Duration::ZERO,
                failover: true,
            });
        }
        if let Some(cd) = min_cooldown {
            if cd > MAX_STREAM_RETRY_WAIT {
                return None;
            }
            let wait = if cd.is_zero() {
                Duration::ZERO
            } else {
                cd.saturating_add(Duration::from_millis(50))
            };
            return Some(StreamRetryPlan {
                wait,
                failover: false,
            });
        }
    }
    let wait = err
        .retry_after()
        .map(|d| d.min(MAX_STREAM_RETRY_WAIT))
        .unwrap_or_else(|| stream_backoff_delay(stream_try));
    Some(StreamRetryPlan {
        wait,
        failover: false,
    })
}

fn truncate_chars(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max.saturating_sub(3)).collect();
    format!("{prefix}...")
}
