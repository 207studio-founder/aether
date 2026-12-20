use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortMode {
    #[default]
    Adaptive,
    Fixed,
}

#[derive(Debug, Clone, Default)]
pub struct StepFeedback {
    pub has_error: bool,
    pub is_test_failure: bool,
    pub loop_or_rollback: bool,
    pub contract_intercept: bool,
    pub prev_output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
}

impl ModelRoute {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        let mut parts = trimmed.splitn(3, ':');
        let provider = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("invalid route `{spec}`: expected provider:model[:effort]"))?;
        let model = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("invalid route `{spec}`: expected provider:model[:effort]"))?;
        let effort = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Ok(Self {
            provider: provider.to_string(),
            model: model.to_string(),
            effort,
        })
    }

    pub fn label(&self) -> String {
        format!("{}:{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRoute {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct GearshiftEntry {
    pub step: u64,
    pub effort: String,
    pub reason: String,
}

pub struct GearshiftController {
    ceiling: Option<String>,
    mode: EffortMode,
    consecutive_failures: usize,
    synthesis_done: bool,
    steps_since_ceiling: usize,
    recovery_hold: usize,
    base_route: Option<ModelRoute>,
    orient_route: Option<ModelRoute>,
    escalate_route: Option<ModelRoute>,
    route_counts: BTreeMap<String, usize>,
    pub history: Vec<GearshiftEntry>,
}

fn tier_down(ceil_lower: &str) -> &'static str {
    match ceil_lower {
        "xhigh" => "high",
        "high" => "medium",
        "medium" => "low",
        _ => "low",
    }
}

fn orient_tier(ceil_lower: &str) -> &'static str {
    match ceil_lower {
        "xhigh" | "high" => "medium",
        _ => "low",
    }
}

impl GearshiftController {
    pub fn new(ceiling: Option<String>, mode: EffortMode) -> Self {
        Self {
            ceiling,
            mode,
            consecutive_failures: 0,
            synthesis_done: false,
            steps_since_ceiling: 0,
            recovery_hold: 0,
            base_route: None,
            orient_route: None,
            escalate_route: None,
            route_counts: BTreeMap::new(),
            history: Vec::new(),
        }
    }

    pub fn with_routes(
        mut self,
        base: ModelRoute,
        orient: Option<ModelRoute>,
        escalate: Option<ModelRoute>,
    ) -> Self {
        self.base_route = Some(base);
        self.orient_route = orient;
        self.escalate_route = escalate;
        self
    }

    pub fn next_route(&mut self, step: u64, last: Option<&StepFeedback>) -> StepRoute {
        let (effort, reason) = self.next_effort(step, last);
        let fallback = self.base_route.clone().unwrap_or(ModelRoute {
            provider: String::new(),
            model: String::new(),
            effort: effort.clone(),
        });
        let chosen = match reason {
            "init_orient" | "early_orient" | "cruise" => {
                self.orient_route.clone().unwrap_or(fallback)
            }
            "synthesis_pivot"
            | "escalate_recovery"
            | "escalate_failure"
            | "recovery_verify"
            | "post_impl_audit"
            | "periodic_audit" => self.escalate_route.clone().unwrap_or(fallback),
            _ => fallback,
        };
        let label = chosen.label();
        if !chosen.provider.is_empty() || !chosen.model.is_empty() {
            *self.route_counts.entry(label).or_insert(0) += 1;
        }
        StepRoute {
            provider: chosen.provider,
            model: chosen.model,
            effort: chosen.effort.or(effort),
            reason,
        }
    }

    pub fn counts_by_route(&self) -> BTreeMap<String, usize> {
        self.route_counts.clone()
    }

    pub fn next_effort(&mut self, step: u64, last: Option<&StepFeedback>) -> (Option<String>, &'static str) {
        let Some(ceil) = self
            .ceiling
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
        else {
            return (None, "unset");
        };
        let ceil_lower = ceil.to_ascii_lowercase();
        if self.mode == EffortMode::Fixed || matches!(ceil_lower.as_str(), "low" | "none" | "minimal") {
            let reason = if self.mode == EffortMode::Fixed {
                "fixed"
            } else {
                "ceiling_low"
            };
            self.record(step, &ceil, reason);
            return (Some(ceil), reason);
        }

        let (chosen, reason) = if step <= 1 || last.is_none() {
            self.steps_since_ceiling = 1;
            (orient_tier(&ceil_lower).to_string(), "init_orient")
        } else if let Some(fb) = last {
            if fb.loop_or_rollback || fb.contract_intercept {
                self.steps_since_ceiling = 0;
                self.consecutive_failures += 1;
                self.recovery_hold = 1;
                (ceil.clone(), "escalate_recovery")
            } else if fb.has_error {
                self.consecutive_failures += 1;
                if fb.is_test_failure || self.consecutive_failures >= 2 || ceil_lower == "medium" {
                    self.steps_since_ceiling = 0;
                    self.recovery_hold = 1;
                    (ceil.clone(), "escalate_failure")
                } else {
                    self.steps_since_ceiling += 1;
                    (tier_down(&ceil_lower).to_string(), "first_error")
                }
            } else {
                self.consecutive_failures = 0;
                if self.recovery_hold > 0 {
                    self.recovery_hold -= 1;
                    self.steps_since_ceiling = 0;
                    (ceil.clone(), "recovery_verify")
                } else if step == 2 {
                    self.steps_since_ceiling += 1;
                    (orient_tier(&ceil_lower).to_string(), "early_orient")
                } else if !self.synthesis_done {
                    self.synthesis_done = true;
                    self.steps_since_ceiling = 0;
                    (ceil.clone(), "synthesis_pivot")
                } else if fb.prev_output_tokens >= 800 {
                    self.steps_since_ceiling = 0;
                    (ceil.clone(), "post_impl_audit")
                } else if self.steps_since_ceiling >= 4 {
                    self.steps_since_ceiling = 0;
                    (ceil.clone(), "periodic_audit")
                } else {
                    self.steps_since_ceiling += 1;
                    (tier_down(&ceil_lower).to_string(), "cruise")
                }
            }
        } else {
            (ceil.clone(), "default")
        };

        self.record(step, &chosen, reason);
        (Some(chosen), reason)
    }

    pub fn counts_by_effort(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for e in &self.history {
            *counts.entry(e.effort.clone()).or_insert(0) += 1;
        }
        counts
    }

    fn record(&mut self, step: u64, effort: &str, reason: &str) {
        self.history.push(GearshiftEntry {
            step,
            effort: effort.to_string(),
            reason: reason.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_mode_always_holds_ceiling() {
        let mut gs = GearshiftController::new(Some("xhigh".into()), EffortMode::Fixed);
        let (e1, r1) = gs.next_effort(1, None);
        assert_eq!(e1.as_deref(), Some("xhigh"));
        assert_eq!(r1, "fixed");
        let (e2, r2) = gs.next_effort(2, Some(&StepFeedback::default()));
        assert_eq!(e2.as_deref(), Some("xhigh"));
        assert_eq!(r2, "fixed");
    }

    #[test]
    fn adaptive_cruises_high_with_synthesis_and_audit_pulses() {
        let mut gs = GearshiftController::new(Some("xhigh".into()), EffortMode::Adaptive);
        assert_eq!(gs.next_effort(1, None), (Some("medium".into()), "init_orient"));
        assert_eq!(gs.next_effort(2, Some(&StepFeedback::default())), (Some("medium".into()), "early_orient"));
        assert_eq!(gs.next_effort(3, Some(&StepFeedback::default())), (Some("xhigh".into()), "synthesis_pivot"));
        for step in 4..=7 {
            assert_eq!(gs.next_effort(step, Some(&StepFeedback::default())), (Some("high".into()), "cruise"));
        }
        assert_eq!(gs.next_effort(8, Some(&StepFeedback::default())), (Some("xhigh".into()), "periodic_audit"));
        assert_eq!(
            gs.next_effort(9, Some(&StepFeedback { prev_output_tokens: 900, ..Default::default() })),
            (Some("xhigh".into()), "post_impl_audit")
        );
        assert_eq!(
            gs.next_effort(10, Some(&StepFeedback { has_error: true, is_test_failure: true, ..Default::default() })),
            (Some("xhigh".into()), "escalate_failure")
        );
        assert_eq!(
            gs.next_effort(11, Some(&StepFeedback::default())),
            (Some("xhigh".into()), "recovery_verify")
        );
        assert_eq!(
            gs.next_effort(12, Some(&StepFeedback::default())),
            (Some("high".into()), "cruise")
        );
        let counts = gs.counts_by_effort();
        assert_eq!(counts.get("medium"), Some(&2));
        assert_eq!(counts.get("high"), Some(&5));
        assert_eq!(counts.get("xhigh"), Some(&5));
        assert_eq!(counts.get("low"), None);
    }

    #[test]
    fn step_level_cross_provider_routing_switches_between_orient_and_escalate() {
        let base = ModelRoute::parse("openai:gpt-base").unwrap();
        let orient = ModelRoute::parse("google:gemini-fast:low").unwrap();
        let escalate = ModelRoute::parse("anthropic:claude-strong:high").unwrap();
        let mut gs = GearshiftController::new(Some("high".into()), EffortMode::Adaptive)
            .with_routes(base, Some(orient), Some(escalate));

        let r1 = gs.next_route(1, None);
        assert_eq!(r1.provider, "google");
        assert_eq!(r1.model, "gemini-fast");
        assert_eq!(r1.effort.as_deref(), Some("low"));

        let r2 = gs.next_route(2, Some(&StepFeedback::default()));
        assert_eq!(r2.provider, "google");

        let r3 = gs.next_route(3, Some(&StepFeedback::default()));
        assert_eq!(r3.provider, "anthropic");
        assert_eq!(r3.model, "claude-strong");
        assert_eq!(r3.effort.as_deref(), Some("high"));

        let r4 = gs.next_route(4, Some(&StepFeedback { has_error: true, is_test_failure: true, ..Default::default() }));
        assert_eq!(r4.provider, "anthropic");
        assert_eq!(r4.reason, "escalate_failure");

        let counts = gs.counts_by_route();
        assert_eq!(counts.get("google:gemini-fast"), Some(&2));
        assert_eq!(counts.get("anthropic:claude-strong"), Some(&2));
    }
}
