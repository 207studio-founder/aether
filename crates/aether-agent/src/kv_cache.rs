use aether_core::{Message, ToolSpec, Usage};
use std::collections::VecDeque;

pub const MIN_MISSED_TOKENS: u64 = 1_024;
pub const OPENAI_MIN_MISSED_TOKENS: u64 = 2_048;
pub const GEMINI_MIN_MISSED_TOKENS: u64 = 3_072;
const TAIL_GAP_MIN_SAMPLES: usize = 4;
const TAIL_GAP_WINDOW: usize = 32;

pub fn provider_caches_implicitly(provider: &str) -> bool {
    let p = provider.trim().to_ascii_lowercase();
    p.starts_with("openai")
        || p.starts_with("google")
        || p.starts_with("gemini")
        || p.starts_with("antigravity")
}

pub fn min_missed_tokens_for_provider(provider: &str) -> u64 {
    let p = provider.trim().to_ascii_lowercase();
    if p.starts_with("openai") {
        OPENAI_MIN_MISSED_TOKENS
    } else if p.starts_with("google") || p.starts_with("gemini") || p.starts_with("antigravity") {
        GEMINI_MIN_MISSED_TOKENS
    } else {
        MIN_MISSED_TOKENS
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvCacheMissReason {
    Regression,
    PrefixChanged,
    ColdOrStalled,
}

impl KvCacheMissReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regression => "regression",
            Self::PrefixChanged => "prefix_changed",
            Self::ColdOrStalled => "cold_or_stalled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvCacheMiss {
    pub step: u64,
    pub provider: String,
    pub model: String,
    pub reason: KvCacheMissReason,
    pub expected_cached: u64,
    pub actual_cached: u64,
    pub missed_tokens: u64,
    pub prev_cached: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptShape {
    pub provider: String,
    pub model: String,
    pub cache_key: Option<String>,
    pub system_hash: [u8; 32],
    pub tools_hash: [u8; 32],
    pub message_hashes: Vec<[u8; 32]>,
}

impl PromptShape {
    pub fn from_request(
        provider: &str,
        model: &str,
        cache_key: Option<&str>,
        system_prompt: &str,
        tools: &[ToolSpec],
        messages: &[Message],
    ) -> Self {
        let system_hash = *blake3::hash(system_prompt.as_bytes()).as_bytes();
        let tools_bytes = serde_json::to_vec(tools).unwrap_or_default();
        let tools_hash = *blake3::hash(&tools_bytes).as_bytes();
        let message_hashes = messages
            .iter()
            .map(|m| {
                let bytes = serde_json::to_vec(m).unwrap_or_default();
                *blake3::hash(&bytes).as_bytes()
            })
            .collect();
        Self {
            provider: provider.to_string(),
            model: model.to_string(),
            cache_key: cache_key.map(ToString::to_string),
            system_hash,
            tools_hash,
            message_hashes,
        }
    }

    fn same_route(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.model == other.model
            && self.cache_key == other.cache_key
    }

    fn is_prefix_extension_of(&self, prev: &Self) -> bool {
        self.system_hash == prev.system_hash
            && self.tools_hash == prev.tools_hash
            && self.message_hashes.len() >= prev.message_hashes.len()
            && self.message_hashes[..prev.message_hashes.len()] == prev.message_hashes[..]
    }
}

#[derive(Debug, Clone, Default)]
pub struct TailGapModel {
    provider: String,
    gaps: VecDeque<u64>,
    prev_read: Option<u64>,
}

impl TailGapModel {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn same_provider(&self, provider: &str) -> bool {
        !self.provider.is_empty() && self.provider.eq_ignore_ascii_case(provider)
    }

    pub fn tolerance(&self, provider: &str) -> u64 {
        let prior = min_missed_tokens_for_provider(provider);
        if !provider_caches_implicitly(provider) {
            return prior;
        }
        let learned_max = if self.same_provider(provider) {
            self.gaps.iter().copied().max()
        } else {
            None
        };
        match learned_max {
            Some(max) if self.gaps.len() >= TAIL_GAP_MIN_SAMPLES => {
                (max + (max / 4).max(512)).clamp(MIN_MISSED_TOKENS, prior * 4)
            }
            Some(max) => prior.max(max + 512).min(prior * 4),
            None => prior,
        }
    }

    pub fn is_regression(&self, provider: &str, read: u64) -> bool {
        self.same_provider(provider)
            && self
                .prev_read
                .is_some_and(|prev| read.saturating_add(MIN_MISSED_TOKENS) <= prev)
    }

    pub fn is_miss(&self, provider: &str, expected: u64, read: u64) -> bool {
        let missed = expected.saturating_sub(read);
        if missed < MIN_MISSED_TOKENS {
            return false;
        }
        if !provider_caches_implicitly(provider) {
            return missed >= min_missed_tokens_for_provider(provider);
        }
        if self.is_regression(provider, read) {
            return true;
        }
        missed > self.tolerance(provider)
    }

    pub fn observe_clean(&mut self, provider: &str, gap: u64, read: u64) {
        if !self.same_provider(provider) {
            self.reset();
            self.provider = provider.to_ascii_lowercase();
        }
        if self.gaps.len() >= TAIL_GAP_WINDOW {
            self.gaps.pop_front();
        }
        self.gaps.push_back(gap);
        self.prev_read = Some(read);
    }

    pub fn record_read(&mut self, provider: &str, read: u64) {
        if !self.same_provider(provider) {
            self.reset();
            self.provider = provider.to_ascii_lowercase();
        }
        self.prev_read = Some(read);
    }
}

#[derive(Debug, Clone, Default)]
pub struct KvCacheMonitor {
    tail_gap: TailGapModel,
    last_shape: Option<PromptShape>,
    last_prompt_tokens: u64,
    last_cached_boundary: u64,
    pending_shape: Option<PromptShape>,
    pending_prefix_preserved: bool,
    pending_has_baseline: bool,
    total_misses: usize,
    total_missed_tokens: u64,
}

impl KvCacheMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_baseline(&mut self) {
        self.tail_gap.reset();
        self.last_shape = None;
        self.last_prompt_tokens = 0;
        self.last_cached_boundary = 0;
        self.pending_shape = None;
        self.pending_prefix_preserved = false;
        self.pending_has_baseline = false;
    }

    pub fn misses(&self) -> usize {
        self.total_misses
    }

    pub fn missed_tokens(&self) -> u64 {
        self.total_missed_tokens
    }

    pub fn begin_request(&mut self, shape: PromptShape) {
        match &self.last_shape {
            Some(prev) if shape.same_route(prev) => {
                self.pending_has_baseline = self.last_prompt_tokens > 0;
                self.pending_prefix_preserved = shape.is_prefix_extension_of(prev);
            }
            Some(_) => {
                self.tail_gap.reset();
                self.last_prompt_tokens = 0;
                self.last_cached_boundary = 0;
                self.pending_has_baseline = false;
                self.pending_prefix_preserved = true;
            }
            None => {
                self.pending_has_baseline = false;
                self.pending_prefix_preserved = true;
            }
        }
        self.pending_shape = Some(shape);
    }

    pub fn finish_request(&mut self, step: u64, usage: Usage) -> Option<KvCacheMiss> {
        let shape = self.pending_shape.take()?;
        let total_prompt = usage
            .input_tokens
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens);
        if total_prompt == 0 {
            return None;
        }
        let read = usage.cache_read_tokens;
        let implicit = provider_caches_implicitly(&shape.provider);
        let prev_read = self.tail_gap.prev_read.unwrap_or(0);
        let expected = if implicit {
            self.last_prompt_tokens
        } else if self.last_cached_boundary > 0 {
            self.last_cached_boundary
        } else {
            self.last_prompt_tokens
        };

        let mut miss = None;
        if self.pending_has_baseline && expected >= MIN_MISSED_TOKENS {
            let gap = expected.saturating_sub(read);
            if !self.pending_prefix_preserved && gap >= MIN_MISSED_TOKENS {
                miss = Some(KvCacheMiss {
                    step,
                    provider: shape.provider.clone(),
                    model: shape.model.clone(),
                    reason: KvCacheMissReason::PrefixChanged,
                    expected_cached: expected,
                    actual_cached: read,
                    missed_tokens: gap,
                    prev_cached: prev_read,
                });
                self.tail_gap.reset();
                self.tail_gap.record_read(&shape.provider, read);
            } else if self.tail_gap.is_miss(&shape.provider, expected, read) {
                let reason = if self.tail_gap.is_regression(&shape.provider, read) {
                    KvCacheMissReason::Regression
                } else {
                    KvCacheMissReason::ColdOrStalled
                };
                miss = Some(KvCacheMiss {
                    step,
                    provider: shape.provider.clone(),
                    model: shape.model.clone(),
                    reason,
                    expected_cached: expected,
                    actual_cached: read,
                    missed_tokens: gap,
                    prev_cached: prev_read,
                });
                self.tail_gap.record_read(&shape.provider, read);
            } else {
                self.tail_gap.observe_clean(&shape.provider, gap, read);
            }
        } else {
            self.tail_gap.record_read(&shape.provider, read);
        }

        if let Some(ref m) = miss {
            self.total_misses += 1;
            self.total_missed_tokens = self.total_missed_tokens.saturating_add(m.missed_tokens);
        }

        self.last_prompt_tokens = total_prompt;
        self.last_cached_boundary = usage
            .cache_read_tokens
            .saturating_add(usage.cache_write_tokens);
        self.last_shape = Some(shape);
        self.pending_has_baseline = false;
        miss
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::builtin_tools;

    fn shape(provider: &str, model: &str, sys: &str, msgs: &[Message]) -> PromptShape {
        PromptShape::from_request(provider, model, Some("k1"), sys, &builtin_tools(), msgs)
    }

    #[test]
    fn implicit_openai_tail_gap_does_not_false_alarm_and_catches_cold_regression() {
        let mut mon = KvCacheMonitor::new();
        let mut msgs = vec![Message::user_text("start")];

        mon.begin_request(shape("openai", "gpt-6.3-astra", "sys", &msgs));
        assert!(mon
            .finish_request(
                1,
                Usage {
                    input_tokens: 10_000,
                    output_tokens: 200,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }
            )
            .is_none());

        for step in 2..=6 {
            msgs.push(Message::assistant_text(format!("a{step}")));
            msgs.push(Message::user_text(format!("u{step}")));
            let prev_total = 10_000 + (step - 2) * 2_000;
            let cached = prev_total - 1_280;
            let uncached = (prev_total + 2_000) - cached;
            mon.begin_request(shape("openai", "gpt-6.3-astra", "sys", &msgs));
            assert!(
                mon.finish_request(
                    step,
                    Usage {
                        input_tokens: uncached,
                        output_tokens: 150,
                        cache_read_tokens: cached,
                        cache_write_tokens: 0,
                    }
                )
                .is_none(),
                "clean tail gap at step {step} must not alarm"
            );
        }
        assert_eq!(mon.misses(), 0);

        msgs.push(Message::assistant_text("a7"));
        msgs.push(Message::user_text("u7"));
        mon.begin_request(shape("openai", "gpt-6.3-astra", "sys", &msgs));
        let miss = mon
            .finish_request(
                7,
                Usage {
                    input_tokens: 22_000,
                    output_tokens: 100,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            )
            .expect("cold drop must fire miss");
        assert_eq!(miss.reason, KvCacheMissReason::Regression);
        assert_eq!(miss.actual_cached, 0);
        assert_eq!(mon.misses(), 1);
        assert_eq!(mon.missed_tokens(), 20_000);
    }

    #[test]
    fn explicit_anthropic_breakpoint_flags_drop_and_compaction_reset_stays_silent() {
        let mut mon = KvCacheMonitor::new();
        let mut msgs = vec![Message::user_text("hello")];

        mon.begin_request(shape("anthropic", "claude-sonnet-5-5", "sys", &msgs));
        assert!(mon
            .finish_request(
                1,
                Usage {
                    input_tokens: 500,
                    output_tokens: 100,
                    cache_read_tokens: 0,
                    cache_write_tokens: 8_000,
                }
            )
            .is_none());

        msgs.push(Message::assistant_text("ok"));
        mon.begin_request(shape("anthropic", "claude-sonnet-5-5", "sys", &msgs));
        let miss = mon
            .finish_request(
                2,
                Usage {
                    input_tokens: 6_000,
                    output_tokens: 100,
                    cache_read_tokens: 4_000,
                    cache_write_tokens: 0,
                },
            )
            .expect("anthropic explicit drop must alarm");
        assert_eq!(miss.reason, KvCacheMissReason::ColdOrStalled);
        assert_eq!(miss.missed_tokens, 4_000);

        mon.reset_baseline();
        let compacted_msgs = vec![Message::user_text("compacted handoff")];
        mon.begin_request(shape("anthropic", "claude-sonnet-5-5", "sys", &compacted_msgs));
        assert!(mon
            .finish_request(
                3,
                Usage {
                    input_tokens: 2_000,
                    output_tokens: 100,
                    cache_read_tokens: 0,
                    cache_write_tokens: 2_000,
                }
            )
            .is_none());
        assert_eq!(mon.misses(), 1);
    }

    #[test]
    fn detects_unexpected_prefix_mutation_and_ignores_route_switch() {
        let mut mon = KvCacheMonitor::new();
        let msgs = vec![Message::user_text("task")];

        mon.begin_request(shape("openai", "gpt-6.3-astra", "sys-v1", &msgs));
        assert!(mon
            .finish_request(
                1,
                Usage {
                    input_tokens: 6_000,
                    output_tokens: 80,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }
            )
            .is_none());

        mon.begin_request(shape("openai", "gpt-6.3-astra", "sys-v2-mutated", &msgs));
        let miss = mon
            .finish_request(
                2,
                Usage {
                    input_tokens: 6_200,
                    output_tokens: 80,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            )
            .expect("prefix mutation must fire PrefixChanged");
        assert_eq!(miss.reason, KvCacheMissReason::PrefixChanged);

        mon.begin_request(shape("anthropic", "claude-sonnet-5-5", "sys-v2-mutated", &msgs));
        assert!(mon
            .finish_request(
                3,
                Usage {
                    input_tokens: 6_200,
                    output_tokens: 80,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }
            )
            .is_none());
    }
}
