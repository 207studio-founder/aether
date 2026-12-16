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
    pub has_mutation: bool,
    pub loop_or_rollback: bool,
    pub contract_intercept: bool,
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
    consecutive_readonly: usize,
    consecutive_failures: usize,
    has_mutated: bool,
    synthesis_done: bool,
    pub history: Vec<GearshiftEntry>,
}

impl GearshiftController {
    pub fn new(ceiling: Option<String>, mode: EffortMode) -> Self {
        Self {
            ceiling,
            mode,
            consecutive_readonly: 0,
            consecutive_failures: 0,
            has_mutated: false,
            synthesis_done: false,
            history: Vec::new(),
        }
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
            ("medium".to_string(), "init_orient")
        } else if let Some(fb) = last {
            if fb.loop_or_rollback || fb.contract_intercept {
                self.consecutive_readonly = 0;
                self.consecutive_failures += 1;
                (ceil.to_string(), "escalate_recovery")
            } else if fb.has_error {
                self.consecutive_readonly = 0;
                self.consecutive_failures += 1;
                if fb.is_test_failure || self.consecutive_failures >= 2 || ceil_lower == "medium" {
                    (ceil.to_string(), "escalate_failure")
                } else {
                    ("high".to_string(), "first_error")
                }
            } else {
                self.consecutive_failures = 0;
                if fb.has_mutation {
                    self.has_mutated = true;
                    self.consecutive_readonly = 0;
                    ("medium".to_string(), "clean_impl")
                } else if !self.has_mutated {
                    self.consecutive_readonly += 1;
                    if self.consecutive_readonly >= 2 && !self.synthesis_done {
                        self.synthesis_done = true;
                        (ceil.to_string(), "synthesis_pivot")
                    } else {
                        ("low".to_string(), "readonly_explore")
                    }
                } else {
                    self.consecutive_readonly += 1;
                    ("low".to_string(), "readonly_check")
                }
            }
        } else {
            (ceil.to_string(), "default")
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
        let (e2, r2) = gs.next_effort(2, Some(&StepFeedback { has_mutation: true, ..Default::default() }));
        assert_eq!(e2.as_deref(), Some("xhigh"));
        assert_eq!(r2, "fixed");
    }

    #[test]
    fn adaptive_shifts_across_explore_pivot_impl_and_failure() {
        let mut gs = GearshiftController::new(Some("xhigh".into()), EffortMode::Adaptive);
        assert_eq!(gs.next_effort(1, None).0.as_deref(), Some("medium"));
        assert_eq!(gs.next_effort(2, Some(&StepFeedback::default())).0.as_deref(), Some("low"));
        let (e3, r3) = gs.next_effort(3, Some(&StepFeedback::default()));
        assert_eq!(e3.as_deref(), Some("xhigh"));
        assert_eq!(r3, "synthesis_pivot");
        assert_eq!(
            gs.next_effort(4, Some(&StepFeedback { has_mutation: true, ..Default::default() })).0.as_deref(),
            Some("medium")
        );
        assert_eq!(
            gs.next_effort(5, Some(&StepFeedback { has_error: true, is_test_failure: true, ..Default::default() })).0.as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            gs.next_effort(6, Some(&StepFeedback { loop_or_rollback: true, ..Default::default() })).0.as_deref(),
            Some("xhigh")
        );
        let counts = gs.counts_by_effort();
        assert_eq!(counts.get("medium"), Some(&2));
        assert_eq!(counts.get("low"), Some(&1));
        assert_eq!(counts.get("xhigh"), Some(&3));
    }
}
