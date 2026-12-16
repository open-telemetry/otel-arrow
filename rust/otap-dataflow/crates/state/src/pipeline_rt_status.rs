// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Observed per-core pipeline runtime status and phase transition logic.

use crate::ObservedEventRingBuffer;
use crate::conditions::{
    Condition, ConditionKind, ConditionReason, ConditionState, ConditionStatus,
};
use crate::error::Error;
use crate::error::Error::InvalidTransition;
use crate::phase::{DeletionMode, FailReason, PipelinePhase};
use chrono::{DateTime, Utc};
use otel_arrow_dfe_telemetry::event::{
    EngineEvent, ErrorEvent as ErrEv, ErrorSummary, EventType, ObservedEvent, RequestEvent as Req,
    SuccessEvent as OkEv,
};
use serde::Serialize;
use serde::ser::SerializeStruct;
use std::time::SystemTime;

/// The per-core status of a pipeline runtime.
#[derive(Debug, Clone)]
pub struct PipelineRuntimeStatus {
    /// Current phase of the pipeline instance.
    pub(crate) phase: PipelinePhase,

    /// Timestamp of the most recent event/heartbeat received for this core.
    pub(crate) last_heartbeat_time: SystemTime,

    /// Latest observed event from this core
    pub(crate) recent_events: ObservedEventRingBuffer,

    /// Set when a *graceful* delete has been requested while the pipeline is
    /// actively handling work. The Draining state will transition to Deleting
    /// as soon as we see `Drained` with this flag set.
    pub(crate) delete_pending: bool,

    /// Condition tracking whether the configuration has been accepted.
    pub(crate) accepted_condition: ConditionState,

    /// Condition tracking whether the core is ready to process telemetry.
    pub(crate) ready_condition: ConditionState,
}

/// Outcome of applying an event to the current phase.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(variant_size_differences)]
pub enum ApplyOutcome {
    /// The event was ignored or idempotent; no phase or flags changed.
    NoChange,
    /// The phase changed in response to the event.
    Transition {
        from: PipelinePhase,
        to: PipelinePhase,
    },
    ///
    /// Only an internal flag changed (e.g. `delete_pending`) while the phase stayed the same.
    FlagChange { name: &'static str, value: bool },
}

impl Default for PipelineRuntimeStatus {
    fn default() -> Self {
        Self {
            phase: PipelinePhase::Pending,
            last_heartbeat_time: SystemTime::now(),
            recent_events: ObservedEventRingBuffer::new(5),
            delete_pending: false,
            accepted_condition: ConditionState::new(
                ConditionStatus::False,
                Some(ConditionReason::Pending),
                Some("Pipeline runtime (core) is awaiting configuration validation.".to_string()),
                None,
            ),
            ready_condition: ConditionState::new(
                ConditionStatus::False,
                Some(ConditionReason::Pending),
                Some("Pipeline runtime (core) is not ready to process data.".to_string()),
                None,
            ),
        }
    }
}

impl PipelineRuntimeStatus {
    pub(crate) fn apply_event(&mut self, event: EngineEvent) -> Result<ApplyOutcome, Error> {
        let timestamp = event.time;
        let outcome = self.apply(event.r#type.clone());
        self.last_heartbeat_time = timestamp;
        if outcome.is_ok() {
            self.refresh_conditions(&event);
        }
        self.recent_events.push(ObservedEvent::Engine(event));
        outcome
    }

    fn refresh_conditions(&mut self, event: &EngineEvent) {
        let timestamp = event.time;
        match &event.r#type {
            EventType::Success(OkEv::Admitted) => {
                let message = event.message.clone().or_else(|| {
                    Some(
                        "Pipeline runtime (core) configuration validated and accepted.".to_string(),
                    )
                });
                _ = self.accepted_condition.update(
                    ConditionStatus::True,
                    Some(ConditionReason::ConfigValid),
                    message,
                    timestamp,
                );
            }
            EventType::Success(OkEv::Ready) => {
                if self.phase != PipelinePhase::Running {
                    return;
                }
                let message = event.message.clone().or_else(|| {
                    Some(
                        "Pipeline runtime (core) is running and ready to process data.".to_string(),
                    )
                });
                _ = self.ready_condition.update(
                    ConditionStatus::True,
                    Some(ConditionReason::Running),
                    message,
                    timestamp,
                );
            }
            EventType::Success(OkEv::UpdateApplied) => {
                let message = event.message.clone().or_else(|| {
                    Some("Pipeline update applied; core is serving traffic.".to_string())
                });
                _ = self.ready_condition.update(
                    ConditionStatus::True,
                    Some(ConditionReason::UpdateApplied),
                    message,
                    timestamp,
                );
            }
            EventType::Success(OkEv::RollbackComplete) => {
                let message = event.message.clone().or_else(|| {
                    Some("Rollback complete; core restored to last known good.".to_string())
                });
                _ = self.ready_condition.update(
                    ConditionStatus::True,
                    Some(ConditionReason::Running),
                    message,
                    timestamp,
                );
            }
            EventType::Success(OkEv::Drained) => {
                let message = event.message.clone().or_else(|| {
                    Some(
                        "Pipeline runtime (core) drained; waiting for shutdown or deletion."
                            .to_string(),
                    )
                });
                _ = self.ready_condition.update(
                    ConditionStatus::False,
                    Some(ConditionReason::Drained),
                    message,
                    timestamp,
                );
            }
            EventType::Success(OkEv::Deleted) => {
                let message = event
                    .message
                    .clone()
                    .or_else(|| Some("Pipeline runtime (core) resources deleted.".to_string()));
                let message_clone = message.clone();
                _ = self.accepted_condition.update(
                    ConditionStatus::False,
                    Some(ConditionReason::Deleted),
                    message_clone,
                    timestamp,
                );
                _ = self.ready_condition.update(
                    ConditionStatus::False,
                    Some(ConditionReason::Deleted),
                    message,
                    timestamp,
                );
            }
            EventType::Success(OkEv::UpdateAdmitted) => {
                if self.ready_condition.status != ConditionStatus::True {
                    let message = event.message.clone().or_else(|| {
                        Some(
                            "Pipeline runtime (core) update admitted and will begin applying."
                                .to_string(),
                        )
                    });
                    _ = self.ready_condition.update(
                        ConditionStatus::True,
                        Some(ConditionReason::Updating),
                        message,
                        timestamp,
                    );
                }
            }
            EventType::Success(
                OkEv::IngressDrainStarted
                | OkEv::ReceiversDrained
                | OkEv::DownstreamShutdownStarted,
            )
            | EventType::Error(ErrEv::DrainDeadlineReached) => {}
            EventType::Error(err) => {
                let (reason, message) = error_reason_and_message(err, event);
                _ = self.ready_condition.update(
                    ConditionStatus::False,
                    Some(reason.clone()),
                    message.clone(),
                    timestamp,
                );
                if matches!(err, ErrEv::AdmissionError(_) | ErrEv::ConfigRejected(_)) {
                    _ = self.accepted_condition.update(
                        ConditionStatus::False,
                        Some(reason),
                        message,
                        timestamp,
                    );
                }
            }
            EventType::Request(req) => match req {
                Req::StartRequested => {
                    let message = event
                        .message
                        .clone()
                        .or_else(|| Some("Start requested; awaiting admission.".to_string()));
                    _ = self.accepted_condition.update(
                        ConditionStatus::False,
                        Some(ConditionReason::StartRequested),
                        message,
                        timestamp,
                    );
                }
                Req::ShutdownRequested => {
                    let message = event
                        .message
                        .clone()
                        .or_else(|| Some("Shutdown requested; core will drain.".to_string()));
                    _ = self.ready_condition.update(
                        ConditionStatus::False,
                        Some(ConditionReason::ShutdownRequested),
                        message,
                        timestamp,
                    );
                }
                Req::DeleteRequested => {
                    let message = event
                        .message
                        .clone()
                        .or_else(|| Some("Delete requested; core entering draining.".to_string()));
                    _ = self.ready_condition.update(
                        ConditionStatus::False,
                        Some(ConditionReason::DeleteRequested),
                        message,
                        timestamp,
                    );
                }
                Req::ForceDeleteRequested => {
                    let message = event.message.clone().or_else(|| {
                        Some("Force delete requested; pipeline runtime (core) will terminate immediately.".to_string())
                    });
                    _ = self.ready_condition.update(
                        ConditionStatus::False,
                        Some(ConditionReason::ForceDeleteRequested),
                        message,
                        timestamp,
                    );
                }
            },
        }
    }

    /// Returns the current Accepted condition for this runtime instance.
    #[must_use]
    pub const fn accepted_condition(&self) -> &ConditionState {
        &self.accepted_condition
    }

    #[must_use]
    /// Returns the current Ready condition for this runtime instance.
    pub const fn ready_condition(&self) -> &ConditionState {
        &self.ready_condition
    }

    #[must_use]
    /// Returns the serialized condition pair for this runtime instance.
    pub fn conditions(&self) -> [Condition; 2] {
        [
            Condition::from_state(ConditionKind::Accepted, &self.accepted_condition),
            Condition::from_state(ConditionKind::Ready, &self.ready_condition),
        ]
    }

    /// Returns the current phase for this runtime instance.
    #[must_use]
    pub const fn phase(&self) -> PipelinePhase {
        self.phase
    }

    /// Apply a single observed event to this pipeline.
    /// Returns what changed (if anything) or an Error::InvalidTransition.
    pub(crate) fn apply(&mut self, event_type: EventType) -> Result<ApplyOutcome, Error> {
        let current_phase = self.phase;
        let outcome = match (current_phase, event_type) {
            // ----- Pending
            (PipelinePhase::Pending, EventType::Success(OkEv::Admitted)) => {
                self.goto(PipelinePhase::Starting)
            }
            (PipelinePhase::Pending, EventType::Error(ErrEv::AdmissionError(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::AdmissionError))
            }
            (PipelinePhase::Pending, EventType::Request(Req::DeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Graceful)
            }
            (PipelinePhase::Pending, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }
            (PipelinePhase::Pending, EventType::Request(Req::StartRequested)) => {
                ApplyOutcome::NoChange
            }

            // ----- Starting
            (PipelinePhase::Starting, EventType::Success(OkEv::Ready)) => {
                self.goto(PipelinePhase::Running)
            }
            (PipelinePhase::Starting, EventType::Request(Req::ShutdownRequested)) => {
                self.goto(PipelinePhase::Draining)
            }
            (PipelinePhase::Starting, EventType::Error(ErrEv::ConfigRejected(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::ConfigRejected))
            }
            (PipelinePhase::Starting, EventType::Request(Req::DeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Graceful)
            }
            (PipelinePhase::Starting, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Running
            (PipelinePhase::Running, EventType::Success(OkEv::UpdateAdmitted)) => {
                self.goto(PipelinePhase::Updating)
            }
            (PipelinePhase::Running, EventType::Request(Req::ShutdownRequested)) => {
                self.goto(PipelinePhase::Draining)
            }
            (PipelinePhase::Running, EventType::Error(ErrEv::RuntimeError(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::RuntimeError))
            }
            (PipelinePhase::Running, EventType::Request(Req::DeleteRequested)) => {
                self.delete_pending = true;
                self.goto(PipelinePhase::Draining)
            }
            (PipelinePhase::Running, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Updating
            (PipelinePhase::Updating, EventType::Success(OkEv::UpdateApplied)) => {
                self.goto(PipelinePhase::Running)
            }
            (PipelinePhase::Updating, EventType::Error(ErrEv::UpdateFailed(_))) => {
                self.goto(PipelinePhase::RollingBack)
            }
            (PipelinePhase::Updating, EventType::Request(Req::DeleteRequested)) => {
                self.delete_pending = true;
                self.goto(PipelinePhase::Draining)
            }
            (PipelinePhase::Updating, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- RollingBack
            (PipelinePhase::RollingBack, EventType::Success(OkEv::RollbackComplete)) => {
                self.goto(PipelinePhase::Running)
            }
            (PipelinePhase::RollingBack, EventType::Error(ErrEv::RollbackFailed(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::RollbackFailed))
            }
            (PipelinePhase::RollingBack, EventType::Request(Req::DeleteRequested)) => {
                self.delete_pending = true;
                self.goto(PipelinePhase::Draining)
            }
            (PipelinePhase::RollingBack, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Draining
            (PipelinePhase::Draining, EventType::Success(OkEv::Drained)) if self.delete_pending => {
                self.delete_pending = false;
                self.goto(PipelinePhase::Deleting(DeletionMode::Graceful))
            }
            (PipelinePhase::Draining, EventType::Success(OkEv::Drained)) => {
                self.goto(PipelinePhase::Stopped)
            }
            (PipelinePhase::Draining, EventType::Error(ErrEv::DrainError(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::DrainError))
            }
            (PipelinePhase::Draining, EventType::Error(ErrEv::RuntimeError(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::RuntimeError))
            }
            (PipelinePhase::Draining, EventType::Request(Req::DeleteRequested)) => {
                if !self.delete_pending {
                    self.delete_pending = true;
                    ApplyOutcome::FlagChange {
                        name: "delete_pending",
                        value: true,
                    }
                } else {
                    ApplyOutcome::NoChange
                }
            }
            (PipelinePhase::Draining, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Stopped
            (PipelinePhase::Stopped, EventType::Request(Req::StartRequested)) => {
                self.goto(PipelinePhase::Pending)
            }
            (PipelinePhase::Stopped, EventType::Request(Req::DeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Graceful)
            }
            (PipelinePhase::Stopped, EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Rejected
            (PipelinePhase::Rejected(_), EventType::Request(Req::StartRequested)) => {
                self.goto(PipelinePhase::Pending)
            }
            (PipelinePhase::Rejected(_), EventType::Request(Req::DeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Graceful)
            }
            (PipelinePhase::Rejected(_), EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Failed (can still delete)
            (PipelinePhase::Failed(_), EventType::Request(Req::StartRequested)) => {
                self.goto(PipelinePhase::Pending)
            }
            (PipelinePhase::Failed(_), EventType::Request(Req::DeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Graceful)
            }
            (PipelinePhase::Failed(_), EventType::Request(Req::ForceDeleteRequested)) => {
                self.go_to_deleting(DeletionMode::Forced)
            }

            // ----- Deleting (idempotent delete requests)
            (PipelinePhase::Deleting(_), EventType::Success(OkEv::Deleted)) => {
                self.goto(PipelinePhase::Deleted)
            }
            (PipelinePhase::Deleting(_), EventType::Error(ErrEv::DeleteError(_))) => {
                self.goto(PipelinePhase::Failed(FailReason::DeleteError))
            }
            (PipelinePhase::Deleting(_), EventType::Request(Req::DeleteRequested))
            | (PipelinePhase::Deleting(_), EventType::Request(Req::ForceDeleteRequested)) => {
                ApplyOutcome::NoChange
            }

            // ----- Deleted (terminal)
            (PipelinePhase::Deleted, _) => {
                /* Ignore everything; already terminal */
                ApplyOutcome::NoChange
            }

            // ----- Idempotent or benign no-ops
            (PipelinePhase::Starting, EventType::Success(OkEv::Admitted))
            | (PipelinePhase::Running, EventType::Success(OkEv::Ready))
            | (PipelinePhase::Updating, EventType::Success(OkEv::UpdateAdmitted))
            | (PipelinePhase::RollingBack, EventType::Error(ErrEv::UpdateFailed(_)))
            | (PipelinePhase::Starting, EventType::Success(OkEv::IngressDrainStarted))
            | (PipelinePhase::Running, EventType::Success(OkEv::IngressDrainStarted))
            | (PipelinePhase::Updating, EventType::Success(OkEv::IngressDrainStarted))
            | (PipelinePhase::RollingBack, EventType::Success(OkEv::IngressDrainStarted))
            | (PipelinePhase::Draining, EventType::Success(OkEv::IngressDrainStarted))
            | (PipelinePhase::Draining, EventType::Success(OkEv::Ready))
            | (PipelinePhase::Draining, EventType::Success(OkEv::ReceiversDrained))
            | (PipelinePhase::Draining, EventType::Success(OkEv::DownstreamShutdownStarted))
            | (PipelinePhase::Draining, EventType::Error(ErrEv::DrainDeadlineReached))
            | (PipelinePhase::Draining, EventType::Request(Req::ShutdownRequested))
            | (PipelinePhase::Stopped, EventType::Success(OkEv::Drained)) => ApplyOutcome::NoChange,

            // Everything else is considered programmer error (strict mode).
            (phase, ev) => {
                return Err(InvalidTransition {
                    phase,
                    event: Box::new(ev),
                    message: "event not valid for current phase",
                });
            }
        };

        Ok(outcome)
    }

    /// Apply many events in sequence (oldest -> newest).
    pub fn apply_many<I: IntoIterator<Item = EventType>>(
        &mut self,
        events: I,
    ) -> Result<(), Error> {
        for ev in events {
            _ = self.apply(ev)?;
        }
        Ok(())
    }

    // Helper function: record a phase transition.
    fn goto(&mut self, to: PipelinePhase) -> ApplyOutcome {
        if to != self.phase {
            let from = self.phase;
            self.phase = to;
            match (from, to) {
                (PipelinePhase::Failed(from_reason), PipelinePhase::Failed(to_reason)) => {
                    if from_reason != to_reason {
                        ApplyOutcome::FlagChange {
                            name: "fail_reason",
                            value: true,
                        }
                    } else {
                        ApplyOutcome::NoChange
                    }
                }
                (PipelinePhase::Deleting(from_del_mode), PipelinePhase::Deleting(to_del_mpde)) => {
                    if from_del_mode != to_del_mpde {
                        ApplyOutcome::FlagChange {
                            name: "deletion_mode",
                            value: true,
                        }
                    } else {
                        ApplyOutcome::NoChange
                    }
                }
                _ => ApplyOutcome::Transition { from, to }, /* valid transition */
            }
        } else {
            // Idempotency: repeated events in the same phase are no-ops.
            ApplyOutcome::NoChange
        }
    }

    // Centralizes entering Deleting and resets flags.
    fn go_to_deleting(&mut self, mode: DeletionMode) -> ApplyOutcome {
        self.delete_pending = false;
        self.goto(PipelinePhase::Deleting(mode))
    }
}

fn error_reason_and_message(err: &ErrEv, event: &EngineEvent) -> (ConditionReason, Option<String>) {
    let reason = match err {
        ErrEv::AdmissionError(_) => ConditionReason::AdmissionError,
        ErrEv::ConfigRejected(_) => ConditionReason::ConfigRejected,
        ErrEv::UpdateFailed(_) => ConditionReason::UpdateFailed,
        ErrEv::RollbackFailed(_) => ConditionReason::RollbackFailed,
        ErrEv::DrainError(_) => ConditionReason::DrainError,
        ErrEv::DrainDeadlineReached => ConditionReason::DrainError,
        ErrEv::RuntimeError(_) => ConditionReason::RuntimeError,
        ErrEv::DeleteError(_) => ConditionReason::DeleteError,
    };

    let message = event.message.clone().or_else(|| match err {
        ErrEv::AdmissionError(summary)
        | ErrEv::ConfigRejected(summary)
        | ErrEv::UpdateFailed(summary)
        | ErrEv::RollbackFailed(summary)
        | ErrEv::DrainError(summary)
        | ErrEv::RuntimeError(summary)
        | ErrEv::DeleteError(summary) => summary_message(summary),
        ErrEv::DrainDeadlineReached => event
            .message
            .clone()
            .or_else(|| Some("Drain deadline reached before natural completion.".to_string())),
    });

    (reason, message)
}

fn summary_message(summary: &ErrorSummary) -> Option<String> {
    match summary {
        ErrorSummary::Pipeline { message, .. } => Some(message.clone()),
        ErrorSummary::Node { message, .. } => Some(message.clone()),
    }
}

impl Serialize for PipelineRuntimeStatus {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut state = serializer.serialize_struct("PipelineRuntimeStatus", 4)?;
        state.serialize_field("phase", &self.phase)?;
        let last_heartbeat_time: DateTime<Utc> = self.last_heartbeat_time.into();
        state.serialize_field("lastHeartbeatTime", &last_heartbeat_time.to_rfc3339())?;
        let conditions = self.conditions();
        state.serialize_field("conditions", &conditions)?;
        state.serialize_field("deletePending", &self.delete_pending)?;
        if !self.recent_events.is_empty() {
            state.serialize_field("recentEvents", &self.recent_events)?;
        }
        state.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::event::{
        ErrorEvent as ErrEv, ErrorSummary, RequestEvent as Req, SuccessEvent as OkEv,
    };

    #[test]
    fn happy_path_to_stopped() {
        let mut p = PipelineRuntimeStatus::default();
        p.apply_many([
            EventType::Success(OkEv::Admitted),
            EventType::Success(OkEv::Ready),
            EventType::Request(Req::ShutdownRequested),
            EventType::Success(OkEv::Drained),
        ])
        .unwrap();
        assert_eq!(p.phase, PipelinePhase::Stopped);
    }

    #[test]
    fn update_then_rollback_then_run() {
        let mut p = PipelineRuntimeStatus::default();
        p.apply_many([
            EventType::Success(OkEv::Admitted),
            EventType::Success(OkEv::Ready),
        ])
        .unwrap();
        p.apply_many([
            EventType::Success(OkEv::UpdateAdmitted),
            EventType::Error(ErrEv::UpdateFailed(ErrorSummary::Pipeline {
                error_kind: "".to_string(),
                message: "".to_string(),
                source: None,
            })),
        ])
        .unwrap();
        assert_eq!(p.phase, PipelinePhase::RollingBack);
        _ = p.apply(EventType::Success(OkEv::RollbackComplete)).unwrap();
        assert_eq!(p.phase, PipelinePhase::Running);
    }

    #[test]
    fn graceful_delete_from_running() {
        let mut p = PipelineRuntimeStatus::default();
        p.apply_many([
            EventType::Success(OkEv::Admitted),
            EventType::Success(OkEv::Ready),
        ])
        .unwrap();
        _ = p.apply(EventType::Request(Req::DeleteRequested)).unwrap();
        assert_eq!(p.phase, PipelinePhase::Draining);
        _ = p.apply(EventType::Success(OkEv::Drained)).unwrap();
        assert_eq!(p.phase, PipelinePhase::Deleting(DeletionMode::Graceful));
    }

    #[test]
    fn force_delete_from_updating() {
        let mut p = PipelineRuntimeStatus::default();
        p.apply_many([
            EventType::Success(OkEv::Admitted),
            EventType::Success(OkEv::Ready),
            EventType::Success(OkEv::UpdateAdmitted),
        ])
        .unwrap();
        _ = p
            .apply(EventType::Request(Req::ForceDeleteRequested))
            .unwrap();
        assert_eq!(p.phase, PipelinePhase::Deleting(DeletionMode::Forced));
    }

    #[test]
    fn deleting_to_deleted_and_error() {
        let mut p = PipelineRuntimeStatus {
            phase: PipelinePhase::Deleting(DeletionMode::Graceful),
            ..PipelineRuntimeStatus::default()
        };
        _ = p.apply(EventType::Success(OkEv::Deleted)).unwrap();
        assert_eq!(p.phase, PipelinePhase::Deleted);

        let mut p2 = PipelineRuntimeStatus {
            phase: PipelinePhase::Deleting(DeletionMode::Forced),
            ..PipelineRuntimeStatus::default()
        };
        _ = p2
            .apply(EventType::Error(ErrEv::DeleteError(
                ErrorSummary::Pipeline {
                    error_kind: "".to_string(),
                    message: "".to_string(),
                    source: None,
                },
            )))
            .unwrap();
        assert_eq!(p2.phase, PipelinePhase::Failed(FailReason::DeleteError));
    }

    #[test]
    fn draining_runtime_error_becomes_terminal_failure() {
        let mut p = PipelineRuntimeStatus::default();
        p.apply_many([
            EventType::Success(OkEv::Admitted),
            EventType::Success(OkEv::Ready),
            EventType::Request(Req::ShutdownRequested),
        ])
        .unwrap();

        _ = p
            .apply(EventType::Error(ErrEv::RuntimeError(
                ErrorSummary::Pipeline {
                    error_kind: "".to_string(),
                    message: "late send failed during shutdown".to_string(),
                    source: None,
                },
            )))
            .unwrap();

        assert_eq!(p.phase, PipelinePhase::Failed(FailReason::RuntimeError));
    }

    #[test]
    fn invalid_transition_is_error() {
        let mut p = PipelineRuntimeStatus::default(); // Pending
        let err = p.apply(EventType::Success(OkEv::Ready)).unwrap_err();
        assert!(matches!(err, InvalidTransition { .. }));
        assert_eq!(p.phase, PipelinePhase::Pending); // unchanged
    }

    /// Validates that the state machine rejects `Ready` if `Admitted` was never
    /// applied. A core in `Pending` must not silently advance to `Running` on an
    /// incomplete lifecycle sequence.
    #[test]
    fn skipped_admitted_causes_ready_rejection() {
        use std::collections::HashSet;

        let total_cores: usize = 64;
        // Simulate the cores whose Admitted event was dropped by the channel.
        let dropped_cores: HashSet<usize> = [5, 10, 15, 49, 50, 51].into_iter().collect();

        let mut statuses: Vec<PipelineRuntimeStatus> = (0..total_cores)
            .map(|_| PipelineRuntimeStatus::default())
            .collect();

        // Step 1: Only cores whose Admitted was NOT dropped advance to Starting.
        for (core, status) in statuses.iter_mut().enumerate() {
            if !dropped_cores.contains(&core) {
                let outcome = status.apply(EventType::Success(OkEv::Admitted)).unwrap();
                assert!(matches!(
                    outcome,
                    ApplyOutcome::Transition {
                        from: PipelinePhase::Pending,
                        to: PipelinePhase::Starting
                    }
                ));
            }
        }

        // Step 2: Ready arrives for every core (the channel has drained by now).
        let mut stuck_count = 0;
        for (core, status) in statuses.iter_mut().enumerate() {
            match status.apply(EventType::Success(OkEv::Ready)) {
                Ok(_) => {
                    // Core received both Admitted and Ready => Running.
                    assert_eq!(status.phase, PipelinePhase::Running);
                    assert!(
                        !dropped_cores.contains(&core),
                        "core {core} should not have reached Running"
                    );
                }
                Err(InvalidTransition { phase, .. }) => {
                    // Core whose Admitted was dropped => still Pending.
                    assert_eq!(phase, PipelinePhase::Pending);
                    assert!(
                        dropped_cores.contains(&core),
                        "core {core} unexpectedly stuck in Pending"
                    );
                    stuck_count += 1;
                }
                Err(e) => panic!("unexpected error for core {core}: {e}"),
            }
        }

        assert_eq!(
            stuck_count,
            dropped_cores.len(),
            "Every core with a dropped Admitted should be stuck in Pending"
        );
    }
}
