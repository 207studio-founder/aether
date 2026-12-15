use aether_core::{
    builtin_tools, AttemptIdentity, ContentBlock, ContextAssembler, Message, Meter, ModelPricing,
    ToolCall, ToolResult, Usage,
};
use aether_exec::{ExecContext, ToolExecutor};
use aether_wire::{CompletionRequest, StreamEvent, WireClient};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    ToolStart { name: String, id: String },
    ToolEnd { name: String, id: String, is_error: bool, output: String },
    MeterLine(String),
    TurnDone { final_text: String, turns: u64, meter_line: String },
    Error(String),
}

pub struct AgentConfig {
    pub provider: String,
    pub model: String,
    pub max_turns: u64,
    pub max_tokens: u32,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
}

pub struct AgentLoop {
    wire: Arc<WireClient>,
    executor: Arc<ToolExecutor>,
    assembler: ContextAssembler,
    meter: Meter,
    identity: AttemptIdentity,
    task_state_path: Option<PathBuf>,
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
            identity,
            task_state_path,
        }
    }

    pub fn executor(&self) -> &Arc<ToolExecutor> {
        &self.executor
    }

    pub fn meter(&self) -> &Meter {
        &self.meter
    }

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

        let tools = builtin_tools();

        for step in 1..=cfg.max_turns {
            let turn_id = format!("{}:s{step}", self.identity.turn_id);
            self.executor
                .context()
                .set_turn_attempt(&turn_id, &self.identity.attempt_id);

            let assembled = {
                let ctx = self.executor.context();
                let tree = ctx.tree.lock().unwrap();
                self.assembler.assemble(&tree)
            };

            let mut turn_text = String::new();
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            let mut turn_usage = Usage::default();
            let mut stream_err: Option<String> = None;

            for stream_try in 0..3u64 {
                turn_text.clear();
                tool_calls.clear();
                turn_usage = Usage::default();
                stream_err = None;

                let req = CompletionRequest {
                    model: cfg.model.clone(),
                    system_prompt: assembled.system_prompt.clone(),
                    messages: assembled.messages.clone(),
                    tools: tools.clone(),
                    cache_breakpoint_index: assembled.cache_breakpoint_index,
                    max_tokens: cfg.max_tokens,
                    reasoning_effort: cfg.reasoning_effort.clone(),
                    prompt_cache_key: Some(format!("aether:{}", self.identity.task_id)),
                    service_tier: cfg.service_tier.clone(),
                };

                let mut rx = match self.wire.stream_completion(&cfg.provider, req).await {
                    Ok(rx) => rx,
                    Err(e) => {
                        let msg = e.to_string();
                        self.identity = self.identity.next_attempt();
                        self.executor
                            .context()
                            .set_turn_attempt(&turn_id, &self.identity.attempt_id);
                        stream_err = Some(msg);
                        break;
                    }
                };

                while let Some(ev_res) = rx.recv().await {
                    match ev_res {
                        Ok(StreamEvent::TextDelta(d)) => {
                            turn_text.push_str(&d);
                            if let Some(tx) = &events_tx {
                                let _ = tx.send(AgentEvent::TextDelta(d)).await;
                            }
                        }
                        Ok(StreamEvent::ToolCall(tc)) => {
                            tool_calls.push(tc);
                        }
                        Ok(StreamEvent::Usage(u)) => {
                            turn_usage = u;
                        }
                        Ok(StreamEvent::Done) => break,
                        Err(e) => {
                            stream_err = Some(e.to_string());
                            break;
                        }
                    }
                }

                if let Some(ref _msg) = stream_err {
                    if tool_calls.is_empty() && turn_text.is_empty() && stream_try < 2 {
                        self.identity = self.identity.next_attempt();
                        self.executor
                            .context()
                            .set_turn_attempt(&turn_id, &self.identity.attempt_id);
                        tokio::time::sleep(std::time::Duration::from_millis(
                            750 * (stream_try + 1),
                        ))
                        .await;
                        continue;
                    }
                }
                break;
            }

            if let Some(msg) = stream_err {
                if let Some(tx) = &events_tx {
                    let _ = tx.send(AgentEvent::Error(msg.clone())).await;
                }
                return Err(msg);
            }

            self.meter.record_turn(assembled.estimated_tokens as u64, turn_usage);
            let meter_line = self.meter.format_line();
            if let Some(tx) = &events_tx {
                let _ = tx.send(AgentEvent::MeterLine(meter_line.clone())).await;
            }

            let mut assistant_blocks = Vec::new();
            if !turn_text.is_empty() {
                assistant_blocks.push(ContentBlock::Text {
                    text: turn_text.clone(),
                });
            }
            for tc in &tool_calls {
                assistant_blocks.push(ContentBlock::ToolUse(tc.clone()));
            }

            if tool_calls.is_empty() {
                if !assistant_blocks.is_empty() {
                    let mut tree = self.executor.context().tree.lock().unwrap();
                    tree.append_message(Message::assistant_blocks(assistant_blocks))
                        .map_err(|e| e.to_string())?;
                }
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
                        })
                        .await;
                }
            }

            let results = self.executor.execute_batch(tool_calls.clone()).await;

            if let Some(tx) = &events_tx {
                for r in &results {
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
                if let Some(res) = results.get(idx) {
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
                tree.append_message(Message::tool_results(normalized_results))
                    .map_err(|e| e.to_string())?;
            }
            self.persist_task_state();
        }

        Err(format!("exceeded max_turns ({})", cfg.max_turns))
    }

    fn persist_task_state(&self) {
        if let Some(path) = &self.task_state_path {
            let st = self.executor.context().task_state.lock().unwrap().clone();
            let _ = st.save_atomic(path);
        }
    }
}
