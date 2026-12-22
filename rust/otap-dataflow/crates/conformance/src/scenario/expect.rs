// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Vocabulary shared by the YAML behavior recipes. Each runner declares the
//! observations it can actually establish in a phase of the deployment.

use anyhow::{Result, ensure};
use serde::Deserialize;
use std::collections::BTreeSet;

/// One required observation. The runner supplies the synchronization boundary.
#[derive(Deserialize, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Expect {
    DeliveryAttempts {
        service: String,
        statuses: Vec<u16>,
        same_record: bool,
    },
    AcceptedRecords {
        service: String,
        delivery: Delivery,
    },
    AdmittedRecords {
        node: String,
        count: String,
    },
    RecordFidelity {
        match_by: String,
        preserve: BTreeSet<String>,
        preserve_types: bool,
        preserve_array_order: bool,
        ignore_record_order: bool,
    },
    MetricIncrease {
        node: String,
        name: String,
    },
    MetricValue {
        node: String,
        name: String,
        equals: u64,
    },
    AdmissionPaused {
        node: String,
    },
    ControlResponsive {
        node: String,
    },
    NoUpstreamNack {},
    RouteFull {
        node: String,
    },
    RouteIdle {
        node: String,
    },
    ObserverContinuity {},
}

#[derive(Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    None,
    ExactlyOnce,
}

impl Expect {
    pub fn delivery(service: &str, delivery: Delivery) -> Self {
        Self::AcceptedRecords {
            service: service.into(),
            delivery,
        }
    }

    pub fn gauge(name: &str, equals: u64) -> Self {
        Self::MetricValue {
            node: "subject".into(),
            name: name.into(),
            equals,
        }
    }
}

/// An omitted assertion must never turn a broken contract green. Also reject
/// duplicate or unsupported assertions instead of silently ignoring them.
#[derive(Deserialize)]
#[serde(transparent)]
pub struct Rules(Vec<Expect>);

impl Rules {
    pub fn require(&self, phase: &str, required: impl IntoIterator<Item = Expect>) -> Result<()> {
        let mut remaining: Vec<_> = self.0.iter().collect();
        for rule in required {
            let Some(index) = remaining.iter().position(|item| **item == rule) else {
                anyhow::bail!("{phase}: missing required observation {rule:?}");
            };
            let _ = remaining.swap_remove(index);
        }
        ensure!(
            remaining.is_empty(),
            "{phase}: duplicate or unsupported observations {remaining:?}"
        );
        Ok(())
    }
}
