// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Typed YAML vocabulary and deployment evidence shared with the report renderers.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// One required observation. The runner supplies the synchronization boundary.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Rule {
    /// Deployed wire pipeline is ready to accept the workload.
    PipelineReady {},
    /// The backend returned a retryable status for the first log.
    TransientRefusal {
        /// Loopback service name.
        service: String,
    },
    /// A request has reached a backend that withholds its response.
    ResponseHeld {
        /// Loopback service name.
        service: String,
    },
    /// Work is waiting at the subject input.
    UpstreamBacklog {
        /// Pipeline node ID.
        node: String,
        /// Lower bound on pending messages.
        minimum: u64,
    },
    /// Ingress must wait for downstream acknowledgement.
    NoPrematureAck {},
    /// The processor consumes the remaining input after release.
    AdmissionResumed {
        /// Pipeline node ID.
        node: String,
    },
    /// Every input request completes successfully.
    AllInputsAcknowledged {},
    /// The requested graceful shutdown completes.
    ShutdownCompleted {},
    /// Compare the response sequence and log contents for each ID.
    DeliveryAttempts {
        /// Loopback service name.
        service: String,
        /// HTTP responses per submitted record.
        statuses: Vec<u16>,
        /// Require identical logs on every attempt.
        same_record: bool,
    },
    /// Account for every ID at one backend.
    AcceptedRecords {
        /// Loopback service name.
        service: String,
        /// Expected multiplicity at this output.
        delivery: Delivery,
    },
    /// Logs consumed by the node.
    AdmittedRecords {
        /// Pipeline node ID.
        node: String,
        /// Required share of submitted logs.
        count: String,
    },
    /// Compare decoded OTLP fields across the wire.
    RecordFidelity {
        /// Record identity key.
        match_by: String,
        /// Fields compared after decoding.
        preserve: BTreeSet<String>,
        /// Check scalar types.
        preserve_types: bool,
        /// Compare array elements positionally.
        preserve_array_order: bool,
        /// Allow records to arrive in different batches or order.
        ignore_record_order: bool,
    },
    /// Require the counter delta implied by the workload.
    MetricIncrease {
        /// Pipeline node ID.
        node: String,
        /// Fully qualified metric name.
        name: String,
    },
    /// Check a documented gauge value.
    MetricValue {
        /// Pipeline node ID.
        node: String,
        /// Fully qualified metric name.
        name: String,
        /// Required sample value.
        equals: u64,
    },
    /// No further input is consumed during sustained saturation.
    AdmissionPaused {
        /// Pipeline node ID.
        node: String,
    },
    /// The control message counter advances during saturation.
    ControlResponsive {
        /// Pipeline node ID.
        node: String,
    },
    /// Ingress must not refuse requests during saturation.
    NoUpstreamNack {},
    /// The selected output queue reaches its configured capacity.
    RouteFull {
        /// Pipeline node ID.
        node: String,
    },
    /// Parallel fan-out reaches a second destination while the first is blocked.
    RouteProgress {
        /// Loopback service name.
        service: String,
    },
    /// The other output remains empty and writable.
    RouteIdle {
        /// Pipeline node ID.
        node: String,
    },
    /// An unrelated pipeline delivers on its original generation.
    ObserverContinuity {},
}

/// Delivery accounting for this finite workload.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    /// No deliveries.
    None,
    /// Each submitted ID occurs once.
    ExactlyOnce,
}

impl Rule {
    /// Target one capture backend.
    #[must_use]
    pub fn delivery(service: &str, delivery: Delivery) -> Self {
        Self::AcceptedRecords {
            service: service.into(),
            delivery,
        }
    }

    /// Target one subject gauge.
    #[must_use]
    pub fn gauge(name: &str, equals: u64) -> Self {
        Self::MetricValue {
            node: "subject".into(),
            name: name.into(),
            equals,
        }
    }
}

/// A diagnostic has no predicate. Its absence or value cannot affect a verdict.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Diagnostic {
    /// Number of messages waiting at a node.
    QueueDepth {
        /// Pipeline node ID.
        node: String,
    },
    /// Logs consumed by the node.
    AdmittedRecords {
        /// Pipeline node ID.
        node: String,
    },
    /// Requests awaiting a held response.
    PendingRequests {
        /// Loopback service name.
        service: String,
    },
    /// HTTP attempts seen by the capture backend, including retries.
    ExportRequests {
        /// Loopback service name.
        service: String,
    },
    /// Milliseconds from release to completed acknowledgements.
    RecoveryDuration {},
    /// Milliseconds spent requesting and verifying shutdown.
    ShutdownDuration {},
}

/// Names are shared by the three sections and ordered within each scenario.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// After startup.
    Ready,
    /// After closing the wire capture.
    Delivered,
    /// On the first transient backend error.
    Refused,
    /// While one destination is blocked.
    Saturated,
    /// After releasing the blocked response or recovering from refusal.
    Recovered,
    /// While the partial batch is pending.
    BeforeShutdown,
    /// After graceful pipeline shutdown.
    AfterShutdown,
}

/// State of an individual rule or aggregate deployment verdict.
#[derive(Deserialize, Serialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The runner did not reach this rule.
    Unexercised,
    /// The operating condition was observed.
    Established,
    /// All required evidence was present.
    Passed,
    /// A contract violation was observed.
    Failed,
    /// The experiment did not establish the required evidence.
    #[default]
    Inconclusive,
}

impl Status {
    /// Stable report spelling.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Unexercised => "unexercised",
            Self::Established => "established",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Inconclusive => "inconclusive",
        }
    }
}

/// Preserve the exact rule (including target and delivery policy) in JSON.
#[derive(Deserialize, Serialize, Debug)]
pub struct Step {
    /// Observation boundary.
    pub phase: Phase,
    /// Required observation from the recipe.
    pub rule: Rule,
    /// Outcome for this rule.
    pub status: Status,
}

/// One diagnostic sample. Unavailable readings have no value.
#[derive(Deserialize, Serialize, Debug)]
pub struct Reading {
    /// Observation boundary.
    pub phase: Phase,
    /// Requested measurement.
    pub signal: Diagnostic,
    /// Duration values use milliseconds. A missing sample stays null.
    pub value: Option<u64>,
}

/// Evidence retained even when the deployment stops early.
#[derive(Deserialize, Serialize, Debug, Default)]
pub struct Evidence {
    /// Deployment result. Both failure and inconclusive block a passing run.
    pub verdict: Status,
    /// Conditions required to exercise the scenario.
    pub establish: Vec<Step>,
    /// Contract assertions.
    pub expect: Vec<Step>,
    /// Optional readings that cannot affect the result.
    pub observe: Vec<Reading>,
}

impl Evidence {
    /// A concrete violation takes priority even if it prevented saturation.
    /// An unobserved condition or incomplete proof can never produce a pass.
    #[must_use]
    pub fn assessed_status(&self) -> Status {
        if self.expect.iter().any(|r| r.status == Status::Failed) {
            Status::Failed
        } else if self.establish.is_empty()
            || self.expect.is_empty()
            || self
                .establish
                .iter()
                .any(|r| r.status != Status::Established)
            || self.expect.iter().any(|r| r.status != Status::Passed)
        {
            Status::Inconclusive
        } else {
            Status::Passed
        }
    }
}
