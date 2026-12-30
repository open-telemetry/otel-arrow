// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Attributes describing the resource, engine, pipeline, and node context.
//!
//! Note: At the moment, these attributes are used for metrics aggregation and reporting.

use otel_arrow_dfe_telemetry::attributes::AttributeValue;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set};
use std::collections::BTreeMap;

/// Convert from config `AttributeValue` to telemetry `AttributeValue`.
#[must_use]
pub fn config_to_telemetry_attr(
    value: &otel_arrow_dfe_config::pipeline::telemetry::AttributeValue,
) -> AttributeValue {
    use otel_arrow_dfe_config::pipeline::telemetry::AttributeValue as ConfigValue;
    match value {
        ConfigValue::String(s) => AttributeValue::String(s.clone()),
        ConfigValue::Bool(b) => AttributeValue::Boolean(*b),
        ConfigValue::I64(i) => AttributeValue::Int(*i),
        ConfigValue::F64(f) => AttributeValue::Double(*f),
        ConfigValue::Array(arr) => {
            // Encode arrays as a string representation
            AttributeValue::String(format!("{:?}", arr))
        }
    }
}

/// Convert a map of config `TelemetryAttribute`s to a telemetry `BTreeMap`,
/// extracting just the keys and values.
#[must_use]
pub fn config_map_to_telemetry(
    map: &std::collections::HashMap<
        String,
        otel_arrow_dfe_config::pipeline::telemetry::TelemetryAttribute,
    >,
) -> BTreeMap<String, AttributeValue> {
    map.iter()
        .map(|(k, attr)| (k.clone(), config_to_telemetry_attr(attr.value())))
        .collect()
}

/// The output port that a node-owned metric set reports on.
#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
pub struct PortAttributes {
    /// Port id.
    #[attribute_key = "port.id"]
    pub port_id: String,
}

/// The topic that the metric sets of a topic node report on.
#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
pub struct TopicAttributes {
    /// Topic name.
    pub topic: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::attributes::AttributeEnum;

    /// Scenario: Channel entity dimensions are represented by closed enum value sets.
    /// Guarantees: Their cardinalities and exported lowercase values remain stable.
    #[test]
    fn channel_attribute_enums_have_stable_values() {
        assert_eq!(ChannelKind::CARDINALITY, 2);
        assert_eq!(ChannelKind::VARIANTS, &["control", "pdata"]);
        assert_eq!(ChannelMode::CARDINALITY, 2);
        assert_eq!(ChannelMode::VARIANTS, &["local", "shared"]);
        assert_eq!(ChannelType::CARDINALITY, 2);
        assert_eq!(ChannelType::VARIANTS, &["mpsc", "mpmc"]);
        assert_eq!(ChannelImplementation::CARDINALITY, 3);
        assert_eq!(
            ChannelImplementation::VARIANTS,
            &["internal", "tokio", "flume"]
        );
    }
}

/// Payload carried by an internal channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, AttributeEnum)]
pub enum ChannelKind {
    /// Engine control messages.
    Control,
    /// Pipeline telemetry data.
    Pdata,
}

/// Concurrency boundary crossed by an internal channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, AttributeEnum)]
pub enum ChannelMode {
    /// Both endpoints run on the same local executor.
    Local,
    /// The channel can cross thread or executor boundaries.
    Shared,
}

/// Producer/consumer topology supported by an internal channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, AttributeEnum)]
pub enum ChannelType {
    /// Multiple producers and a single consumer.
    Mpsc,
    /// Multiple producers and multiple consumers.
    Mpmc,
}

/// Runtime implementation backing an internal channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, AttributeEnum)]
pub enum ChannelImplementation {
    /// OTAP Dataflow's internal local channel implementation.
    Internal,
    /// Tokio's channel implementation.
    Tokio,
    /// Flume's channel implementation.
    Flume,
}
