// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! One fixture envelope for scheduling deployments and comparing their coverage.
//! The runner supplies typed probes and file preparation. The reporter retains
//! those fields as data, so comparing recipes needs no engine dependencies.
use super::Observations;
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// An entry in the live rollout catalog, keyed by the production component URN.
#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Fixture<P = Value, A = Value> {
    /// Registered subject of all three operations.
    pub urn: String,
    /// How to drive and observe the running subject.
    pub probe: P,
    /// Local services started before the rollout.
    #[serde(default)]
    pub services: BTreeSet<Service>,
    /// Files installed before each operation.
    #[serde(default)]
    pub prepare: A,
    /// Host prerequisites that must all be enabled.
    #[serde(default)]
    pub requires: BTreeSet<String>,
    /// Initial config template, also used on change unless overridden.
    pub config: Value,
    /// Replacement config template.
    pub change_config: Option<Value>,
}

/// Local resources understood by the fixture runner.
#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Service {
    /// Private checkpoint directory under a trusted parent.
    StateDirectory,
    /// Shared pipeline topics.
    Topics,
    /// Loopback identity service.
    AzureIdentity,
    /// Local discovery and ingestion over TLS.
    Geneva,
    /// Mock broker.
    Kafka,
}

impl<P, A> Fixture<P, A> {
    /// Parse the same catalog for planning, reporting and baseline comparisons.
    pub fn index(bytes: &[u8]) -> Result<BTreeMap<String, Self>>
    where
        Self: serde::de::DeserializeOwned,
    {
        let mut entries = BTreeMap::new();
        for fixture in serde_yaml::from_slice::<Vec<Self>>(bytes)? {
            let urn = fixture.urn.clone();
            ensure!(
                entries.insert(urn.clone(), fixture).is_none(),
                "duplicate live fixture for {urn}"
            );
        }
        Ok(entries)
    }

    /// None means this host can run the fixture, independently of linkage.
    #[must_use]
    pub fn unmet(&self, enabled: &BTreeSet<String>) -> Option<String> {
        let missing: Vec<_> = self
            .requires
            .difference(enabled)
            .map(String::as_str)
            .collect();
        (!missing.is_empty()).then(|| format!("requires {}", missing.join(", ")))
    }

    /// A host-eligible fixture whose factory disappeared is a separate coverage regression.
    #[must_use]
    pub fn missing_factory(&self, observed: &Observations) -> bool {
        self.unmet(&observed.prerequisites).is_none()
            && !observed.linked_validators.contains_key(&self.urn)
    }

    /// Raw template for the requested stage. The driver renders it in the fixture context.
    #[must_use]
    pub fn template(&self, change: bool) -> &Value {
        if change {
            self.change_config.as_ref().unwrap_or(&self.config)
        } else {
            &self.config
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: a recipe has multiple independent host requirements and a duplicate registration.
    /// Guarantees: either consumer reports all unmet requirements in stable order and rejects duplicate URNs.
    #[test]
    fn fixture_index_and_prerequisites() -> Result<()> {
        let data = b"- {urn: demo, requires: [linux, broker], config: {}, probe: {}}\n";
        let catalog = Fixture::<Value, Value>::index(data)?;
        let fixture = &catalog["demo"];
        let mut enabled = BTreeSet::new();
        assert_eq!(
            fixture.unmet(&enabled).as_deref(),
            Some("requires broker, linux")
        );
        let _ = enabled.insert("linux".into());
        assert_eq!(fixture.unmet(&enabled).as_deref(), Some("requires broker"));
        let _ = enabled.insert("broker".into());
        assert!(fixture.unmet(&enabled).is_none());
        assert!(Fixture::<Value, Value>::index(&data.repeat(2)).is_err());
        Ok(())
    }
}
