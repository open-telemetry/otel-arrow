// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Configuration for the resource enricher processor.

use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_engine::capability::metadata::metadata_lookup::{IndexSpec, KeyShape};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Maximum number of sources in one association rule.
pub const MAX_SOURCES_PER_RULE: usize = 4;

/// Characters that would make an attribute name a wildcard or pattern. v1
/// supports exact names only.
const PATTERN_CHARS: &[char] = &[
    '*', '?', '[', ']', '{', '}', '(', ')', '|', '^', '$', '\\', '+',
];

/// Resource enricher processor configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Rules that pick the lookup key, tried in order. The first rule whose
    /// sources are all present on the resource is used.
    pub associations: Vec<Association>,
    /// Record fields to write onto the resource.
    pub attributes: Vec<AttributeEntry>,
    /// What to do when a destination attribute already exists.
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
}

/// One association rule: an AND of sources.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Association {
    /// Sources that together form the lookup key.
    pub sources: Vec<Source>,
}

/// Where one part of a lookup key comes from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    /// The value of a resource attribute.
    ResourceAttribute {
        /// Attribute name.
        name: String,
    },
    /// The connection peer IP of the batch. Not supported yet; see
    /// <https://github.com/open-telemetry/otel-arrow/issues/3926>.
    Connection,
}

/// One record field to write.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AttributeEntry {
    /// Write the field under the same name.
    Same(String),
    /// Write field `from` under the name `to`.
    Renamed(Rename),
}

/// A `{from, to}` attribute entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    /// Record field name.
    pub from: String,
    /// Destination resource attribute name.
    pub to: String,
}

/// What to do when a destination attribute already exists on the resource.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Keep the existing value and skip the write.
    #[default]
    KeepExisting,
    /// Replace the existing value.
    Overwrite,
}

/// One compiled attribute write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Write {
    pub(super) from: String,
    pub(super) to: String,
}

/// What a resource attribute name is used for in a [`Plan`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct NameSlot {
    /// Index into `Plan::source_names` if the name is a lookup source.
    pub(super) source: Option<usize>,
    /// Index into `Plan::writes` if the name is a write destination.
    pub(super) write: Option<usize>,
}

/// The processor's compiled config.
#[derive(Debug, Clone)]
pub(super) struct Plan {
    /// Distinct source attribute names, in first-use order.
    pub(super) source_names: Vec<String>,
    /// Each rule as indexes into `source_names`, in key order.
    pub(super) rules: Vec<Vec<usize>>,
    /// Writes; destinations are distinct.
    pub(super) writes: Vec<Write>,
    pub(super) conflict_policy: ConflictPolicy,
    /// The spec registered with the metadata provider.
    pub(super) index_spec: IndexSpec,
    /// Every source or destination name, so one scan of the resource
    /// attributes does one map lookup per row.
    pub(super) name_slots: HashMap<String, NameSlot>,
}

fn invalid(error: impl Into<String>) -> ConfigError {
    ConfigError::InvalidUserConfig {
        error: error.into(),
    }
}

fn check_name(what: &str, name: &str) -> Result<(), ConfigError> {
    if name.is_empty() {
        return Err(invalid(format!("{what} must not be empty")));
    }
    if name.contains(PATTERN_CHARS) {
        return Err(invalid(format!(
            "{what} `{name}` contains a wildcard or pattern character; \
             only exact names are supported"
        )));
    }
    Ok(())
}

impl Config {
    /// Parses and validates the processor config.
    pub fn parse(value: &Value) -> Result<Self, ConfigError> {
        let config: Config = serde_json::from_value(value.clone())
            .map_err(|e| invalid(format!("invalid resource_enricher config: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Checks the rules in the "Config rules" section of the design doc.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.associations.is_empty() {
            return Err(invalid("`associations` must not be empty"));
        }
        for (i, rule) in self.associations.iter().enumerate() {
            let n = rule.sources.len();
            if n == 0 || n > MAX_SOURCES_PER_RULE {
                return Err(invalid(format!(
                    "association {i} must have 1 to {MAX_SOURCES_PER_RULE} sources, got {n}"
                )));
            }
            for source in &rule.sources {
                match source {
                    Source::ResourceAttribute { name } => check_name("source name", name)?,
                    Source::Connection if n > 1 => {
                        return Err(invalid(format!(
                            "association {i}: a `connection` source must be the only \
                             source in its rule"
                        )));
                    }
                    Source::Connection => {}
                }
            }
        }
        // Checked after the shape so a malformed rule reports its real problem.
        if self
            .associations
            .iter()
            .any(|rule| rule.sources.contains(&Source::Connection))
        {
            return Err(invalid(
                "`connection` sources are not supported yet; see \
                 https://github.com/open-telemetry/otel-arrow/issues/3926",
            ));
        }

        if self.attributes.is_empty() {
            return Err(invalid("`attributes` must not be empty"));
        }
        let mut destinations = HashSet::new();
        for entry in &self.attributes {
            let (from, to) = entry.from_to();
            check_name("attribute name", from)?;
            check_name("attribute name", to)?;
            if matches!(entry, AttributeEntry::Renamed(_)) && from == to {
                return Err(invalid(format!(
                    "attribute entry `{from}`: `from` and `to` are the same; use the bare name"
                )));
            }
            if !destinations.insert(to) {
                return Err(invalid(format!(
                    "more than one attribute entry writes `{to}`"
                )));
            }
        }
        Ok(())
    }

    /// Compiles a validated config into a [`Plan`].
    pub(super) fn compile(&self) -> Plan {
        let mut source_names: Vec<String> = Vec::new();
        let mut rules = Vec::with_capacity(self.associations.len());
        let mut key_shapes = Vec::with_capacity(self.associations.len());
        for rule in &self.associations {
            let mut indexes = Vec::with_capacity(rule.sources.len());
            let mut names = Vec::with_capacity(rule.sources.len());
            for source in &rule.sources {
                // `validate` rejects connection sources.
                let Source::ResourceAttribute { name } = source else {
                    continue;
                };
                let idx = match source_names.iter().position(|n| n == name) {
                    Some(idx) => idx,
                    None => {
                        source_names.push(name.clone());
                        source_names.len() - 1
                    }
                };
                indexes.push(idx);
                names.push(name.clone());
            }
            rules.push(indexes);
            key_shapes.push(KeyShape::Composite(names));
        }

        let writes: Vec<Write> = self
            .attributes
            .iter()
            .map(|entry| {
                let (from, to) = entry.from_to();
                Write {
                    from: from.to_owned(),
                    to: to.to_owned(),
                }
            })
            .collect();
        let mut record_fields: Vec<String> = Vec::with_capacity(writes.len());
        for write in &writes {
            if !record_fields.contains(&write.from) {
                record_fields.push(write.from.clone());
            }
        }

        let mut name_slots: HashMap<String, NameSlot> = HashMap::new();
        for (i, name) in source_names.iter().enumerate() {
            name_slots.entry(name.clone()).or_default().source = Some(i);
        }
        for (i, write) in writes.iter().enumerate() {
            name_slots.entry(write.to.clone()).or_default().write = Some(i);
        }

        Plan {
            source_names,
            rules,
            writes,
            conflict_policy: self.conflict_policy,
            index_spec: IndexSpec {
                key_shapes,
                record_fields,
            },
            name_slots,
        }
    }
}

impl AttributeEntry {
    /// Returns `(record field, destination attribute)`.
    #[must_use]
    pub fn from_to(&self) -> (&str, &str) {
        match self {
            Self::Same(name) => (name, name),
            Self::Renamed(Rename { from, to }) => (from, to),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_err(value: Value) -> String {
        match Config::parse(&value) {
            Err(ConfigError::InvalidUserConfig { error }) => error,
            other => panic!("expected InvalidUserConfig, got {other:?}"),
        }
    }

    /// Scenario: A config with a composite rule, a single-source rule, bare
    /// and renamed attributes, and no conflict policy is compiled.
    /// Guarantees: Source names are shared across rules, the index spec has
    /// one key shape per rule in rule order and one record field per distinct
    /// `from`, and the conflict policy defaults to `keep_existing`.
    #[test]
    fn compiles_rules_writes_and_index_spec() {
        let config = Config::parse(&json!({
            "associations": [
                {"sources": [{"from": "resource_attribute", "name": "k8s.pod.uid"}]},
                {"sources": [
                    {"from": "resource_attribute", "name": "k8s.pod.name"},
                    {"from": "resource_attribute", "name": "k8s.namespace.name"}
                ]},
                {"sources": [{"from": "resource_attribute", "name": "k8s.pod.uid"}]}
            ],
            "attributes": [
                "k8s.pod.label.app",
                {"from": "k8s.pod.label.app", "to": "service.name"}
            ]
        }))
        .expect("valid config");
        let plan = config.compile();

        assert_eq!(plan.conflict_policy, ConflictPolicy::KeepExisting);
        assert_eq!(
            plan.source_names,
            ["k8s.pod.uid", "k8s.pod.name", "k8s.namespace.name"]
        );
        assert_eq!(plan.rules, vec![vec![0], vec![1, 2], vec![0]]);
        assert_eq!(
            plan.index_spec.key_shapes,
            vec![
                KeyShape::Composite(vec!["k8s.pod.uid".into()]),
                KeyShape::Composite(vec!["k8s.pod.name".into(), "k8s.namespace.name".into()]),
                KeyShape::Composite(vec!["k8s.pod.uid".into()]),
            ]
        );
        assert_eq!(plan.index_spec.record_fields, ["k8s.pod.label.app"]);
        assert_eq!(
            plan.writes,
            vec![
                Write {
                    from: "k8s.pod.label.app".into(),
                    to: "k8s.pod.label.app".into()
                },
                Write {
                    from: "k8s.pod.label.app".into(),
                    to: "service.name".into()
                },
            ]
        );
    }

    /// Scenario: Configs that break each config rule are parsed.
    /// Guarantees: Each is rejected with an error naming the broken rule, so
    /// a bad config fails node build or reload instead of running.
    #[test]
    fn rejects_configs_that_break_the_rules() {
        let uid = json!({"from": "resource_attribute", "name": "k8s.pod.uid"});
        let rule = json!({"sources": [uid]});
        let cases = [
            (
                json!({"associations": [], "attributes": ["a"]}),
                "`associations` must not be empty",
            ),
            (
                json!({"associations": [{"sources": []}], "attributes": ["a"]}),
                "1 to 4 sources",
            ),
            (
                json!({"associations": [{"sources": [uid, uid, uid, uid, uid]}], "attributes": ["a"]}),
                "1 to 4 sources",
            ),
            (
                json!({"associations": [rule], "attributes": []}),
                "`attributes` must not be empty",
            ),
            (
                json!({"associations": [rule], "attributes": ["k8s.pod.label.*"]}),
                "wildcard",
            ),
            (
                json!({"associations": [rule], "attributes": [""]}),
                "must not be empty",
            ),
            (
                json!({"associations": [rule], "attributes": [{"from": "a", "to": "a"}]}),
                "are the same",
            ),
            (
                json!({"associations": [rule], "attributes": ["a", {"from": "b", "to": "a"}]}),
                "more than one attribute entry writes `a`",
            ),
            (
                json!({"associations": [rule], "attributes": ["a"], "conflict_policy": "merge"}),
                "invalid resource_enricher config",
            ),
            (
                json!({"associations": [rule], "attributes": ["a"], "extra": 1}),
                "unknown field",
            ),
            (
                json!({
                    "associations": [{"sources": [
                        {"from": "resource_attribute", "name": "a", "x": 1}
                    ]}],
                    "attributes": ["a"]
                }),
                "unknown field",
            ),
        ];
        for (value, expected) in cases {
            let error = parse_err(value.clone());
            assert!(
                error.contains(expected),
                "config {value} gave `{error}`, expected it to contain `{expected}`"
            );
        }
    }

    /// Scenario: A `connection` source is used alone, and together with a
    /// resource attribute.
    /// Guarantees: Mixing it with another source reports the shape error; used
    /// alone it parses but is rejected as not supported yet (issue 3926).
    #[test]
    fn connection_source_is_shape_checked_then_rejected() {
        let mixed = parse_err(json!({
            "associations": [{"sources": [
                {"from": "connection"},
                {"from": "resource_attribute", "name": "k8s.pod.ip"}
            ]}],
            "attributes": ["k8s.pod.name"]
        }));
        assert!(mixed.contains("must be the only source"), "{mixed}");

        let alone = parse_err(json!({
            "associations": [{"sources": [{"from": "connection"}]}],
            "attributes": ["k8s.pod.name"]
        }));
        assert!(alone.contains("not supported yet"), "{alone}");
        assert!(alone.contains("3926"), "{alone}");
    }
}
