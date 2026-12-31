// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validate every phase before deployment. Keep a partial journal outside
//! the timed future so a timeout cannot discard an earlier observation.
use super::{Diagnostic, Experiment, Phase, Rule};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_conformance_model::experiment::{Evidence, Reading, Status, Step};
use std::collections::BTreeMap;

pub type Phases<T> = BTreeMap<Phase, Vec<T>>;

fn required(
    section: &str,
    phases: &Phases<Rule>,
    rules: impl IntoIterator<Item = (Phase, Rule)>,
) -> Result<Vec<Step>> {
    let mut remaining = phases.clone();
    let mut steps = Vec::new();
    for (phase, rule) in rules {
        let group = remaining.entry(phase).or_default();
        let Some(index) = group.iter().position(|r| *r == rule) else {
            anyhow::bail!("{section}.{phase:?}: missing required rule {rule:?}");
        };
        let _ = group.swap_remove(index);
        steps.push(Step {
            phase,
            rule,
            status: Status::Unexercised,
        });
    }
    ensure!(
        remaining.values().all(Vec::is_empty) && phases.values().all(|v| !v.is_empty()),
        "{section}: empty phase, duplicate or unsupported rules {remaining:?}"
    );
    Ok(steps)
}

impl<S, T> Experiment<S, T> {
    /// Both mandatory sections must match exactly. Diagnostics can be
    /// omitted, but cannot be predicates, target unrelated nodes or repeat.
    pub fn validate(
        &self,
        conditions: impl IntoIterator<Item = (Phase, Rule)>,
        contracts: impl IntoIterator<Item = (Phase, Rule)>,
        available: &[(Phase, Diagnostic)],
    ) -> Result<Trace> {
        let mut observe = Vec::new();
        for (&phase, signals) in &self.observe {
            ensure!(!signals.is_empty(), "observe.{phase:?}: empty phase");
            for signal in signals {
                ensure!(
                    available.contains(&(phase, signal.clone()))
                        && !observe
                            .iter()
                            .any(|r: &Reading| r.phase == phase && &r.signal == signal),
                    "observe.{phase:?}: unsupported or duplicate {signal:?}"
                );
                observe.push(Reading {
                    phase,
                    signal: signal.clone(),
                    value: None,
                });
            }
        }
        Ok(Trace(Evidence {
            verdict: Status::Inconclusive,
            establish: required("establish", &self.establish, conditions)?,
            expect: required("expect", &self.expect, contracts)?,
            observe,
        }))
    }
}

/// Every row starts unexercised. Only an actual measurement changes it.
#[derive(Default)]
pub struct Trace(pub Evidence);

impl Trace {
    pub fn condition(&mut self, phase: Phase, rule: Rule, met: bool) -> Result<()> {
        let step = self
            .0
            .establish
            .iter_mut()
            .find(|s| s.phase == phase && s.rule == rule)
            .with_context(|| format!("unregistered condition {phase:?} {rule:?}"))?;
        step.status = if met {
            Status::Established
        } else {
            Status::Inconclusive
        };
        Ok(())
    }

    /// Only a decoded refusal, early ACK or missed ACK deadline is a violation.
    /// A transport or decoding error leaves the assertion unexercised.
    pub fn acknowledgement(&mut self, phase: Phase, result: Result<()>) -> Result<()> {
        if let Err(error) = &result
            && !error.is::<super::InputViolation>()
        {
            return result;
        }
        self.assertion(phase, Rule::AllInputsAcknowledged {}, result)
    }

    /// A positive result is required for each assertion independently.
    pub fn assertion<T>(&mut self, phase: Phase, rule: Rule, result: Result<T>) -> Result<T> {
        let step = self
            .0
            .expect
            .iter_mut()
            .find(|s| s.phase == phase && s.rule == rule)
            .with_context(|| format!("unregistered assertion {phase:?} {rule:?}"))?;
        step.status = if result.is_ok() {
            Status::Passed
        } else {
            Status::Failed
        };
        result
    }

    /// Save only requested samples. Never issue extra requests or wait for diagnostics.
    pub fn sample(&mut self, phase: Phase, signal: Diagnostic, value: Option<u64>) {
        if let Some(reading) = self
            .0
            .observe
            .iter_mut()
            .find(|r| r.phase == phase && r.signal == signal)
        {
            reading.value = value;
        }
    }
}
