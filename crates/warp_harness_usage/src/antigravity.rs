use crate::api::{
    AntigravityUsage, Attribution, Coverage, CoverageStatus, HarnessUsageSnapshot, UsagePayload,
    UsageSnapshot,
};
use crate::counters::{Accounting, Counters};
use crate::{ExtractedUsage, ExtractionOutcome, Findings, MAX_SCOPE_LENGTH, ReasonCode};

impl From<Counters<5>> for AntigravityUsage {
    fn from(counters: Counters<5>) -> Self {
        let [
            input_tokens,
            output_tokens,
            cached_read_tokens,
            thought_tokens,
            total_tokens,
        ] = counters.values;
        Self {
            input_tokens,
            output_tokens,
            cached_read_tokens,
            thought_tokens,
            total_tokens,
        }
    }
}

/// Accumulates per-model cumulative Antigravity token totals from ACP `usage_update` events.
#[derive(Clone, Debug, Default)]
pub struct AntigravityUsageAccumulator {
    active_model: Option<String>,
    turn: Counters<5>,
    accounting: Accounting<5>,
    findings: Findings,
}

impl AntigravityUsageAccumulator {
    pub fn new(active_model: Option<String>) -> Self {
        Self {
            active_model: normalize_model(active_model),
            ..Self::default()
        }
    }

    pub fn set_active_model(&mut self, model: Option<String>) {
        self.active_model = normalize_model(model);
    }

    /// Marks token coverage as partial when a `usage_update` carried malformed Antigravity usage.
    pub fn record_invalid_update(&mut self) {
        self.findings.token(ReasonCode::InvalidData);
    }

    /// `turnUsage` accumulates across tool calls but resets with each `session/prompt`.
    pub fn begin_turn(&mut self) {
        self.turn = Counters::default();
    }

    /// Attributes the increase in this prompt's usage to the active model.
    pub fn observe_update(&mut self, usage: AntigravityUsage) {
        let values = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_read_tokens,
            usage.thought_tokens,
            usage.total_tokens,
        ];
        if values.iter().flatten().any(|count| *count < 0) {
            self.findings.token(ReasonCode::InvalidData);
            return;
        }
        let mut current = Counters::<5>::default();
        current.values = values;
        if !current.any() {
            self.findings.token(ReasonCode::IncompleteInput);
            return;
        }
        if current.decreased(&self.turn) {
            self.findings.token(ReasonCode::AmbiguousAccounting);
            return;
        }
        let mut counters = current.delta(&self.turn);
        counters.add(&current.new_fields(&self.turn), &mut self.findings);
        self.turn.add(&counters, &mut self.findings);
        if self.accounting.total.any() && !self.accounting.total.same_fields(&counters) {
            self.findings.token(ReasonCode::IncompleteInput);
        }
        self.accounting.total.add(&counters, &mut self.findings);
        let model = match self.active_model.as_deref() {
            Some(model) if model.len() <= MAX_SCOPE_LENGTH => Some(model.to_owned()),
            Some(_) => {
                self.findings.token(ReasonCode::ResourceLimit);
                None
            }
            None => None,
        };
        let attribution = Attribution {
            model,
            ..Default::default()
        };
        self.accounting
            .attribute(&counters, &attribution, &mut self.findings);
    }

    pub fn has_usage(&self) -> bool {
        !self.findings.limit_exceeded && self.accounting.total.any()
    }

    pub fn snapshot(&self) -> ExtractionOutcome {
        if !self.has_usage() {
            return ExtractionOutcome::Unavailable(self.findings.clone().diagnostics());
        }
        let coverage = Coverage {
            token_status: Findings::status(true, self.findings.tokens_partial),
            tool_status: CoverageStatus::Unavailable,
        };
        let accounting = self.accounting.clone();
        let usage = Some(AntigravityUsage::from(accounting.total.clone()));
        let attribution = accounting.groups();
        ExtractionOutcome::Usable(Box::new(ExtractedUsage {
            snapshot: HarnessUsageSnapshot::Antigravity(UsageSnapshot {
                coverage,
                payload: UsagePayload {
                    usage,
                    attribution,
                    tool_calls: None,
                },
            }),
            diagnostics: self.findings.clone().diagnostics(),
        }))
    }
}

fn normalize_model(model: Option<String>) -> Option<String> {
    model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
#[path = "antigravity_tests.rs"]
mod tests;
