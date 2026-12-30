// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Engine-wide internal telemetry configuration.

use crate::settings::telemetry::logs::LogsConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::HashMap, time::Duration};

/// Telemetry backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// The size of the reporting channel, measured in the number of internal metric events shared across all cores.
    #[serde(default = "default_reporting_channel_size")]
    pub reporting_channel_size: usize,
    /// The interval at which metrics are flushed and aggregated by the collector.
    #[serde(with = "humantime_serde", default = "default_reporting_interval")]
    #[schemars(with = "String")]
    pub reporting_interval: Duration,
    /// Sampling interval for engine-wide process and console output metrics. Minimum 100ms, default 5s.
    #[serde(
        with = "humantime_serde",
        default = "default_metrics_sampling_interval"
    )]
    #[schemars(with = "String")]
    pub metrics_sampling_interval: Duration,
    /// The minimum time that the entities and metric sets of a stopped
    /// component, such as a pipeline instance, stay visible on the admin
    /// endpoints `/metrics` and `/api/v1/entities`. Gives scrapers time to
    /// observe the final values. It applies with and without an internal
    /// telemetry receiver. Only a limit of 1,024 stopped components can shorten
    /// it. With a receiver, the next export after this time removes them.
    /// Exports can contain two scopes with equal attributes for about that long
    /// when a new pipeline instance has the generation and core of a stopped
    /// one. Defaults to `0s`.
    #[serde(with = "humantime_serde", default)]
    #[schemars(with = "String")]
    pub metric_unregister_grace_period: Duration,
    /// Enable capture of process-wide engine metrics (the `engine` metric set:
    /// memory, CPU utilization, and memory limiter state). Defaults to `true`.
    /// Console output metrics are reported regardless of this setting.
    #[serde(default = "default_true")]
    pub process_metrics: bool,
    /// Internal logs configuration.
    #[serde(default)]
    pub logs: LogsConfig,
    /// Resource attributes to associate with telemetry data.
    #[serde(default)]
    pub resource: HashMap<String, AttributeValue>,
    /// Resource detectors to run for auto-detected telemetry attributes. On key conflicts,
    /// precedence is explicitly configured `resource` attributes > detectors (a detector later
    /// in the list wins over an earlier one) > the controller's build-info defaults for
    /// `service.name`/`service.version`. An empty list disables auto-detection; an unrecognized
    /// detector name fails engine startup.
    ///
    /// Defaults to `["service_instance", "env", "service_name"]`. Supported detectors: `env`,
    /// `service_name`, `service_instance`, `host`, `os`, `process`, `container`, `k8s`. See the
    /// [`opentelemetry_sdk::resource`](https://docs.rs/opentelemetry_sdk/latest/opentelemetry_sdk/resource/)
    /// and [`opentelemetry-resource-detectors`](https://docs.rs/opentelemetry-resource-detectors)
    /// docs for what each detector emits.
    ///
    /// Note: the `process` detector emits `process.command_args` (the full command line), which
    /// can include secrets passed as CLI arguments. Enable it only where that is acceptable.
    #[serde(default = "default_detectors")]
    pub detectors: Vec<String>,
}

impl TelemetryConfig {
    /// Returns `true` when an upstream log producer routes logs through ITS.
    #[must_use]
    pub const fn routes_logs_through_its(&self) -> bool {
        self.logs.providers.routes_logs_through_its()
    }

    /// Validates the telemetry configuration for every internal signal.
    pub fn validate(&self) -> Result<(), crate::error::Error> {
        if self.reporting_interval.is_zero() {
            return Err(crate::error::Error::InvalidUserConfig {
                error: "engine.telemetry.reporting_interval must be greater than zero".to_string(),
            });
        }
        if self.metrics_sampling_interval < Duration::from_millis(100) {
            return Err(crate::error::Error::InvalidUserConfig {
                error: "engine.telemetry.metrics_sampling_interval must be at least 100ms"
                    .to_string(),
            });
        }
        self.logs.validate()
    }
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            logs: LogsConfig::default(),
            resource: HashMap::default(),
            detectors: default_detectors(),
            reporting_channel_size: default_reporting_channel_size(),
            reporting_interval: default_reporting_interval(),
            metrics_sampling_interval: default_metrics_sampling_interval(),
            metric_unregister_grace_period: Duration::ZERO,
            process_metrics: true,
        }
    }
}

const fn default_true() -> bool {
    true
}

const fn default_reporting_channel_size() -> usize {
    100
}

const fn default_reporting_interval() -> Duration {
    Duration::from_secs(1)
}

const fn default_metrics_sampling_interval() -> Duration {
    Duration::from_secs(5)
}

/// Detectors run when config does not specify a `detectors` list.
///
/// `service_instance` generates a stable id, `env` injects `OTEL_RESOURCE_ATTRIBUTES`, and
/// `service_name` sets `service.name` from `OTEL_SERVICE_NAME`. Host/OS/process/container/k8s
///  detectors probe their surroundings and are opt-in.
fn default_detectors() -> Vec<String> {
    vec![
        "service_instance".to_string(),
        "env".to_string(),
        "service_name".to_string(),
    ]
}

/// Attribute value types for telemetry resource attributes.
#[derive(Debug, Clone, PartialEq, JsonSchema)]
#[serde(untagged)]
pub enum AttributeValue {
    /// String type attribute value.
    String(String),
    /// Boolean type attribute value.
    Bool(bool),
    /// 64-bit integer type attribute value.
    I64(i64),
    /// 64-bit floating point type attribute value.
    F64(f64),
    /// Array type attribute value.
    Array(AttributeValueArray),
}

impl Serialize for AttributeValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            AttributeValue::String(s) => serializer.serialize_str(s),
            AttributeValue::Bool(b) => serializer.serialize_bool(*b),
            AttributeValue::I64(i) => serializer.serialize_i64(*i),
            AttributeValue::F64(f) => serializer.serialize_f64(*f),
            AttributeValue::Array(arr) => arr.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AttributeValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{self, Visitor};

        struct AttributeValueVisitor;

        impl<'de> Visitor<'de> for AttributeValueVisitor {
            type Value = AttributeValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string, boolean, number, or array")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(AttributeValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(AttributeValue::I64(value))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if value > i64::MAX as u64 {
                    let message = format!("value {} out of range (max {})", value, i64::MAX);
                    return Err(de::Error::custom(message));
                }
                Ok(AttributeValue::I64(value as i64))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(AttributeValue::F64(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(AttributeValue::String(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(AttributeValue::String(value))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                // Deserialize all elements as AttributeValue first
                let mut values: Vec<AttributeValue> = Vec::new();
                while let Some(value) = seq.next_element()? {
                    values.push(value);
                }

                if values.is_empty() {
                    // Default to empty string array
                    return Ok(AttributeValue::Array(AttributeValueArray::String(
                        Vec::new(),
                    )));
                }

                // Determine type from first element and convert
                match &values[0] {
                    AttributeValue::Bool(_) => {
                        let bools: Result<Vec<bool>, _> = values
                            .into_iter()
                            .map(|v| match v {
                                AttributeValue::Bool(b) => Ok(b),
                                _ => Err(de::Error::custom("expected all elements to be booleans")),
                            })
                            .collect();
                        Ok(AttributeValue::Array(AttributeValueArray::Bool(bools?)))
                    }
                    AttributeValue::I64(_) => {
                        let ints: Result<Vec<i64>, _> = values
                            .into_iter()
                            .map(|v| match v {
                                AttributeValue::I64(i) => Ok(i),
                                _ => Err(de::Error::custom("expected all elements to be integers")),
                            })
                            .collect();
                        Ok(AttributeValue::Array(AttributeValueArray::I64(ints?)))
                    }
                    AttributeValue::F64(_) => {
                        let floats: Result<Vec<f64>, _> = values
                            .into_iter()
                            .map(|v| match v {
                                AttributeValue::F64(f) => Ok(f),
                                _ => Err(de::Error::custom("expected all elements to be floats")),
                            })
                            .collect();
                        Ok(AttributeValue::Array(AttributeValueArray::F64(floats?)))
                    }
                    AttributeValue::String(_) => {
                        let strings: Result<Vec<String>, _> = values
                            .into_iter()
                            .map(|v| match v {
                                AttributeValue::String(s) => Ok(s),
                                _ => Err(de::Error::custom("expected all elements to be strings")),
                            })
                            .collect();
                        Ok(AttributeValue::Array(AttributeValueArray::String(strings?)))
                    }
                    AttributeValue::Array(_) => {
                        Err(de::Error::custom("nested arrays are not supported"))
                    }
                }
            }
        }

        deserializer.deserialize_any(AttributeValueVisitor)
    }
}

/// Array attribute value types for telemetry resource attributes.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[schemars(untagged)]
pub enum AttributeValueArray {
    /// Array of bools
    Bool(Vec<bool>),
    /// Array of integers
    I64(Vec<i64>),
    /// Array of floats
    F64(Vec<f64>),
    /// Array of strings
    String(Vec<String>),
}

impl Serialize for AttributeValueArray {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            AttributeValueArray::Bool(v) => v.serialize(serializer),
            AttributeValueArray::I64(v) => v.serialize(serializer),
            AttributeValueArray::F64(v) => v.serialize(serializer),
            AttributeValueArray::String(v) => v.serialize(serializer),
        }
    }
}

impl AttributeValue {
    /// Render this attribute value as a single OTel-compatible string,
    /// suitable for downstream consumers that require a flat string
    /// representation (e.g. Prometheus label values or OTLP resource
    /// attributes that have already been narrowed to strings).
    ///
    /// Conversion is round-trip lossless for every variant:
    /// - `String`: cloned verbatim.
    /// - `Bool`: `"true"` / `"false"`.
    /// - `I64`: standard decimal formatting.
    /// - `F64`: Rust's `Display`, which uses the Ryu algorithm -- the
    ///   shortest decimal that round-trips back to the same `f64`.
    /// - `Array`: encoded as a bare JSON array (e.g. `["a","b"]`,
    ///   `[1,2,3]`). JSON preserves element type and order, and avoids
    ///   the variant-tag wrapping that a direct `serde_json::to_string`
    ///   on `AttributeValueArray` would produce.
    #[must_use]
    pub fn to_string_value(&self) -> String {
        match self {
            AttributeValue::String(s) => s.clone(),
            AttributeValue::Bool(b) => b.to_string(),
            AttributeValue::I64(i) => i.to_string(),
            AttributeValue::F64(f) => f.to_string(),
            AttributeValue::Array(arr) => match arr {
                // Serialize the inner `Vec` directly so the output is a
                // bare JSON array, not the externally-tagged
                // `{"String":[...]}` form that serializing the enum
                // variant would yield.
                AttributeValueArray::String(v) => serde_json::to_string(v).unwrap_or_default(),
                AttributeValueArray::Bool(v) => serde_json::to_string(v).unwrap_or_default(),
                AttributeValueArray::I64(v) => serde_json::to_string(v).unwrap_or_default(),
                AttributeValueArray::F64(v) => serde_json::to_string(v).unwrap_or_default(),
            },
        }
    }
}

/// A telemetry attribute with a value and an optional brief description.
///
/// Supports two YAML/JSON forms:
/// - **Bare value**: `attr_name: "value"` (brief defaults to `None`)
/// - **Extended form**: `attr_name: { value: "value", brief: "description" }`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TelemetryAttribute {
    /// Extended form: `{ value: <value>, brief: "..." }`
    Extended {
        /// The attribute value.
        value: AttributeValue,
        /// An optional short description of this attribute.
        brief: Option<String>,
    },
    /// Bare form: just a scalar or array value.
    Bare(AttributeValue),
}

impl TelemetryAttribute {
    /// Create a new telemetry attribute with just a value (no brief).
    #[must_use]
    pub fn new(value: AttributeValue) -> Self {
        Self::Bare(value)
    }

    /// Create a new telemetry attribute with a value and brief description.
    pub fn with_brief(value: AttributeValue, brief: impl Into<String>) -> Self {
        Self::Extended {
            value,
            brief: Some(brief.into()),
        }
    }

    /// Returns a reference to the attribute value.
    #[must_use]
    pub fn value(&self) -> &AttributeValue {
        match self {
            Self::Extended { value, .. } => value,
            Self::Bare(value) => value,
        }
    }

    /// Returns the optional brief description.
    #[must_use]
    pub fn brief(&self) -> Option<&str> {
        match self {
            Self::Extended { brief, .. } => brief.as_deref(),
            Self::Bare(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_attribute_value_to_string_value_scalars() {
        assert_eq!(
            AttributeValue::String("svc-1".into()).to_string_value(),
            "svc-1"
        );
        assert_eq!(AttributeValue::Bool(true).to_string_value(), "true");
        assert_eq!(AttributeValue::Bool(false).to_string_value(), "false");
        assert_eq!(AttributeValue::I64(-42).to_string_value(), "-42");
        assert_eq!(
            AttributeValue::I64(i64::MAX).to_string_value(),
            "9223372036854775807"
        );
        // f64 uses Ryu via Display: shortest round-trippable form.
        assert_eq!(AttributeValue::F64(1.5).to_string_value(), "1.5");
        assert_eq!(AttributeValue::F64(0.1).to_string_value(), "0.1");
    }

    #[test]
    fn test_attribute_value_to_string_value_f64_round_trip_lossless() {
        // Verify the f64 representation parses back to bit-equal value
        // for several non-trivial floats. Guards against silent truncation
        // if the impl is ever changed away from Ryu/Display.
        for &orig in &[
            std::f64::consts::PI,
            1.0e-300_f64,
            1.0e300_f64,
            f64::EPSILON,
            -0.0_f64,
        ] {
            let s = AttributeValue::F64(orig).to_string_value();
            let back: f64 = s.parse().expect("must parse");
            assert_eq!(
                orig.to_bits(),
                back.to_bits(),
                "lossy round-trip for {orig}"
            );
        }
    }

    #[test]
    fn test_attribute_value_to_string_value_arrays_are_bare_json() {
        // Arrays render as bare JSON arrays (no externally-tagged
        // `{"String":[...]}` wrapper) so the output is consumable by
        // generic JSON tooling and Prometheus label values.
        assert_eq!(
            AttributeValue::Array(AttributeValueArray::String(vec!["a".into(), "b".into()]))
                .to_string_value(),
            r#"["a","b"]"#
        );
        assert_eq!(
            AttributeValue::Array(AttributeValueArray::Bool(vec![true, false])).to_string_value(),
            "[true,false]"
        );
        assert_eq!(
            AttributeValue::Array(AttributeValueArray::I64(vec![1, 2, 3])).to_string_value(),
            "[1,2,3]"
        );
        assert_eq!(
            AttributeValue::Array(AttributeValueArray::F64(vec![1.5, 2.5])).to_string_value(),
            "[1.5,2.5]"
        );
        // Empty arrays are still typed but render as `[]`.
        assert_eq!(
            AttributeValue::Array(AttributeValueArray::String(vec![])).to_string_value(),
            "[]"
        );
    }

    #[test]
    fn test_telemetry_config_deserialize() {
        let yaml_str = r#"
            reporting_channel_size: 150
            reporting_interval: "3s"
            metric_unregister_grace_period: "30s"
            resource:
                service.version: "1.0.0"
            "#;
        let config: TelemetryConfig = serde_yaml::from_str(yaml_str).unwrap();

        assert_eq!(config.reporting_channel_size, 150);
        assert_eq!(config.reporting_interval.as_secs(), 3);
        assert_eq!(
            config.metric_unregister_grace_period,
            Duration::from_secs(30)
        );

        if let AttributeValue::String(version) = config.resource.get("service.version").unwrap() {
            assert_eq!(version, "1.0.0");
        } else {
            panic!("Expected service.version to be a String attribute value");
        }
    }

    /// Scenario: a configuration still uses the removed top-level metrics SDK settings.
    /// Guarantees: deserialization reports the unsupported field instead of silently ignoring it.
    #[test]
    fn test_telemetry_config_rejects_legacy_metrics_settings() {
        let error = serde_yaml::from_str::<TelemetryConfig>(
            r#"
            metrics:
                provider: its
            "#,
        )
        .expect_err("legacy metrics settings must be rejected");
        assert!(error.to_string().contains("unknown field `metrics`"));
    }

    /// Scenario: telemetry settings are omitted.
    /// Guarantees: defaults preserve ConsoleAsync logs and the standard metrics cadence.
    #[test]
    fn test_telemetry_config_default() {
        let config = TelemetryConfig::default();
        assert_eq!(config.reporting_channel_size, 100);
        assert_eq!(config.reporting_interval, Duration::from_secs(1));
        assert_eq!(config.metrics_sampling_interval, Duration::from_secs(5));
        assert_eq!(config.metric_unregister_grace_period, Duration::ZERO);
        assert!(config.process_metrics);
        assert!(config.resource.is_empty());
        assert!(!config.routes_logs_through_its());
    }

    /// Scenario: an operator sets `process_metrics: false`, or omits it.
    /// Guarantees: the explicit value is honored and omission keeps process metrics enabled.
    #[test]
    fn test_telemetry_config_process_metrics_switch() {
        let disabled: TelemetryConfig =
            serde_yaml::from_str("process_metrics: false").expect("valid telemetry config");
        assert!(!disabled.process_metrics);

        let omitted: TelemetryConfig =
            serde_yaml::from_str("reporting_interval: 1s").expect("valid telemetry config");
        assert!(omitted.process_metrics);
    }

    /// Scenario: engine sampling is omitted or configured separately from pipeline reporting.
    /// Guarantees: omission keeps 5s and a 20s override leaves reporting unchanged.
    #[test]
    fn metrics_sampling_interval_is_independent_of_reporting() {
        let omitted: TelemetryConfig = serde_yaml::from_str("reporting_interval: 10s").unwrap();
        assert_eq!(omitted.metrics_sampling_interval, Duration::from_secs(5));
        let custom: TelemetryConfig =
            serde_yaml::from_str("metrics_sampling_interval: 20s").unwrap();
        custom.validate().unwrap();
        assert_eq!(custom.metrics_sampling_interval, Duration::from_secs(20));
        assert_eq!(custom.reporting_interval, Duration::from_secs(1));
    }

    /// Scenario: an operator configures sampling at or below the 100ms minimum.
    /// Guarantees: 0ms and 99ms fail validation with the field name, while exactly 100ms is valid.
    #[test]
    fn metrics_sampling_interval_enforces_minimum() {
        for ms in [0, 99] {
            let config = TelemetryConfig {
                metrics_sampling_interval: Duration::from_millis(ms),
                ..Default::default()
            };
            assert!(
                config
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("engine.telemetry.metrics_sampling_interval must be at least 100ms")
            );
        }
        let minimum: TelemetryConfig =
            serde_yaml::from_str("metrics_sampling_interval: 100ms").unwrap();
        minimum.validate().unwrap();
    }

    #[test]
    fn test_zero_reporting_interval_rejected() {
        let config = TelemetryConfig {
            reporting_interval: Duration::ZERO,
            ..Default::default()
        };
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("greater than zero"),
            "expected zero-interval error, got: {err}"
        );
    }

    #[test]
    fn test_attribute_value_deserialize_yaml() {
        let yaml_str = r#"
            string_attr: "example"
            bool_attr: true
            i64_attr: 42
            f64_attr: 1.23
            string_array: ["one", "two", "three"]
            bool_array: [true, false, true]
            i64_array: [1, 2, 3, 4]
            f64_array: [1.1, 2.2, 3.3]
            "#;

        let attrs: HashMap<String, AttributeValue> = serde_yaml::from_str(yaml_str).unwrap();

        match attrs.get("string_attr").unwrap() {
            AttributeValue::String(s) => assert_eq!(s, "example"),
            _ => panic!("Expected string_attr to be a String attribute value"),
        }

        match attrs.get("bool_attr").unwrap() {
            AttributeValue::Bool(b) => assert!(*b),
            _ => panic!("Expected bool_attr to be a Bool attribute value"),
        }

        match attrs.get("i64_attr").unwrap() {
            AttributeValue::I64(i) => assert_eq!(*i, 42),
            _ => panic!("Expected i64_attr to be an I64 attribute value"),
        }

        match attrs.get("f64_attr").unwrap() {
            AttributeValue::F64(f) => assert_eq!(*f, 1.23),
            _ => panic!("Expected f64_attr to be an F64 attribute value"),
        }

        match attrs.get("string_array").unwrap() {
            AttributeValue::Array(AttributeValueArray::String(arr)) => {
                assert_eq!(
                    arr,
                    &vec!["one".to_string(), "two".to_string(), "three".to_string()]
                )
            }
            _ => panic!("Expected string_array to be an Array of Strings"),
        }
    }

    #[test]
    fn test_attribute_value_deserialize_json() {
        let json_str = r#"
            {
                "string_attr": "example",
                "bool_attr": true,
                "i64_attr": 42,
                "f64_attr": 1.23,
                "string_array": ["one", "two", "three"],
                "bool_array": [true, false, true],
                "i64_array": [1, 2, 3, 4],
                "f64_array": [1.1, 2.2, 3.3]
            }
            "#;

        let attrs: HashMap<String, AttributeValue> = serde_json::from_str(json_str).unwrap();

        match attrs.get("string_attr").unwrap() {
            AttributeValue::String(s) => assert_eq!(s, "example"),
            _ => panic!("Expected string_attr to be a String attribute value"),
        }

        match attrs.get("bool_attr").unwrap() {
            AttributeValue::Bool(b) => assert!(*b),
            _ => panic!("Expected bool_attr to be a Bool attribute value"),
        }

        match attrs.get("i64_attr").unwrap() {
            AttributeValue::I64(i) => assert_eq!(*i, 42),
            _ => panic!("Expected i64_attr to be an I64 attribute value"),
        }

        match attrs.get("f64_attr").unwrap() {
            AttributeValue::F64(f) => assert_eq!(*f, 1.23),
            _ => panic!("Expected f64_attr to be an F64 attribute value"),
        }

        match attrs.get("string_array").unwrap() {
            AttributeValue::Array(AttributeValueArray::String(arr)) => {
                assert_eq!(
                    arr,
                    &vec!["one".to_string(), "two".to_string(), "three".to_string()]
                )
            }
            _ => panic!("Expected string_array to be an Array of Strings"),
        }
    }

    #[test]
    fn test_attribute_value_array_empty() {
        let yaml_str = r#"
            empty_array: []
            "#;
        let attrs: HashMap<String, AttributeValue> = serde_yaml::from_str(yaml_str).unwrap();

        match attrs.get("empty_array").unwrap() {
            AttributeValue::Array(arr) => match arr {
                AttributeValueArray::String(vec) => assert!(vec.is_empty()),
                AttributeValueArray::Bool(vec) => assert!(vec.is_empty()),
                AttributeValueArray::I64(vec) => assert!(vec.is_empty()),
                AttributeValueArray::F64(vec) => assert!(vec.is_empty()),
            },
            _ => panic!("Expected empty_array to be an Array attribute value"),
        }
    }

    #[test]
    fn test_attribute_value_array_mixed_types_error() {
        let yaml_str = r#"
            mixed_array: [1, "two", 3]
            "#;
        let result: Result<HashMap<String, AttributeValue>, _> = serde_yaml::from_str(yaml_str);
        if let Err(err) = &result {
            assert!(
                err.to_string()
                    .contains("expected all elements to be integers")
            );
        } else {
            panic!("Expected deserialization to fail for mixed type array");
        }
    }

    #[test]
    fn test_attribute_value_u64_out_of_range_error() {
        let yaml_str = r#"
            out_of_range_value: 9223372036854775808
            "#;
        let result: Result<HashMap<String, AttributeValue>, _> = serde_yaml::from_str(yaml_str);
        if let Err(err) = &result {
            assert!(err.to_string().contains("out of range"));
        } else {
            panic!("Expected deserialization to fail for out of range u64 value");
        }
    }

    #[test]
    fn test_telemetry_attribute_bare_value_yaml() {
        let yaml_str = r#"
            region: "us-west"
            count: 42
            enabled: true
            ratio: 1.5
        "#;
        let attrs: HashMap<String, TelemetryAttribute> = serde_yaml::from_str(yaml_str).unwrap();

        let region = attrs.get("region").unwrap();
        assert_eq!(
            *region.value(),
            AttributeValue::String("us-west".to_string())
        );
        assert_eq!(region.brief(), None);

        let count = attrs.get("count").unwrap();
        assert_eq!(*count.value(), AttributeValue::I64(42));
        assert_eq!(count.brief(), None);

        let enabled = attrs.get("enabled").unwrap();
        assert_eq!(*enabled.value(), AttributeValue::Bool(true));
        assert_eq!(enabled.brief(), None);

        let ratio = attrs.get("ratio").unwrap();
        assert_eq!(*ratio.value(), AttributeValue::F64(1.5));
        assert_eq!(ratio.brief(), None);
    }

    #[test]
    fn test_telemetry_attribute_extended_form_yaml() {
        let yaml_str = r#"
            region:
              value: "us-west"
              brief: "Deployment region"
            count:
              value: 42
        "#;
        let attrs: HashMap<String, TelemetryAttribute> = serde_yaml::from_str(yaml_str).unwrap();

        let region = attrs.get("region").unwrap();
        assert_eq!(
            *region.value(),
            AttributeValue::String("us-west".to_string())
        );
        assert_eq!(region.brief(), Some("Deployment region"));

        let count = attrs.get("count").unwrap();
        assert_eq!(*count.value(), AttributeValue::I64(42));
        assert_eq!(count.brief(), None);
    }

    #[test]
    fn test_telemetry_attribute_mixed_forms_yaml() {
        let yaml_str = r#"
            simple: "hello"
            detailed:
              value: "world"
              brief: "A detailed attribute"
        "#;
        let attrs: HashMap<String, TelemetryAttribute> = serde_yaml::from_str(yaml_str).unwrap();

        assert_eq!(attrs.get("simple").unwrap().brief(), None);
        assert_eq!(
            attrs.get("detailed").unwrap().brief(),
            Some("A detailed attribute")
        );
    }

    #[test]
    fn test_telemetry_attribute_extended_form_json() {
        let json_str = r#"{
            "region": {"value": "us-west", "brief": "Deployment region"},
            "count": 42
        }"#;
        let attrs: HashMap<String, TelemetryAttribute> = serde_json::from_str(json_str).unwrap();

        let region = attrs.get("region").unwrap();
        assert_eq!(
            *region.value(),
            AttributeValue::String("us-west".to_string())
        );
        assert_eq!(region.brief(), Some("Deployment region"));

        let count = attrs.get("count").unwrap();
        assert_eq!(*count.value(), AttributeValue::I64(42));
        assert_eq!(count.brief(), None);
    }

    #[test]
    fn test_telemetry_attribute_serialize_bare() {
        let attr = TelemetryAttribute::new(AttributeValue::String("test".to_string()));
        let json = serde_json::to_string(&attr).unwrap();
        // Without brief, serializes as just the plain value
        assert_eq!(json, r#""test""#);
    }

    #[test]
    fn test_telemetry_attribute_serialize_with_brief() {
        let attr = TelemetryAttribute::with_brief(
            AttributeValue::String("test".to_string()),
            "A test attribute",
        );
        let json = serde_json::to_string(&attr).unwrap();
        assert!(json.contains(r#""value":"test""#));
        assert!(json.contains(r#""brief":"A test attribute""#));
    }

    #[test]
    fn test_attribute_value_yaml_roundtrip_scalars() {
        let attrs: HashMap<String, AttributeValue> = HashMap::from([
            ("s".into(), AttributeValue::String("hello".into())),
            ("b".into(), AttributeValue::Bool(true)),
            ("i".into(), AttributeValue::I64(-42)),
            ("f".into(), AttributeValue::F64(1.5)),
        ]);

        let yaml = serde_yaml::to_string(&attrs).expect("serialize to YAML");
        let back: HashMap<String, AttributeValue> =
            serde_yaml::from_str(&yaml).expect("deserialize from YAML");

        assert_eq!(attrs, back);
    }

    #[test]
    fn test_attribute_value_yaml_roundtrip_arrays() {
        let attrs: HashMap<String, AttributeValue> = HashMap::from([
            (
                "strings".into(),
                AttributeValue::Array(AttributeValueArray::String(vec!["a".into(), "b".into()])),
            ),
            (
                "bools".into(),
                AttributeValue::Array(AttributeValueArray::Bool(vec![true, false])),
            ),
            (
                "ints".into(),
                AttributeValue::Array(AttributeValueArray::I64(vec![1, 2, 3])),
            ),
            (
                "floats".into(),
                AttributeValue::Array(AttributeValueArray::F64(vec![1.5, 2.5])),
            ),
        ]);

        let yaml = serde_yaml::to_string(&attrs).expect("serialize to YAML");
        let back: HashMap<String, AttributeValue> =
            serde_yaml::from_str(&yaml).expect("deserialize from YAML");

        assert_eq!(attrs, back);
    }

    #[test]
    fn test_attribute_value_json_roundtrip() {
        let attrs: HashMap<String, AttributeValue> = HashMap::from([
            ("s".into(), AttributeValue::String("hello".into())),
            ("b".into(), AttributeValue::Bool(true)),
            ("i".into(), AttributeValue::I64(-42)),
            ("f".into(), AttributeValue::F64(1.5)),
            (
                "arr".into(),
                AttributeValue::Array(AttributeValueArray::I64(vec![10, 20])),
            ),
        ]);

        let json = serde_json::to_string(&attrs).expect("serialize to JSON");
        let back: HashMap<String, AttributeValue> =
            serde_json::from_str(&json).expect("deserialize from JSON");

        assert_eq!(attrs, back);
    }

    #[test]
    fn test_attribute_value_serializes_plain_scalars_yaml() {
        // Verify that serialized YAML uses plain scalars, not
        // externally-tagged enum wrappers like `!String`.
        let attrs: HashMap<String, AttributeValue> = HashMap::from([
            ("name".into(), AttributeValue::String("svc".into())),
            ("count".into(), AttributeValue::I64(7)),
        ]);

        let yaml = serde_yaml::to_string(&attrs).expect("serialize to YAML");
        assert!(
            !yaml.contains("!String"),
            "YAML should not contain enum tags, got:\n{yaml}"
        );
        assert!(
            !yaml.contains("!I64"),
            "YAML should not contain enum tags, got:\n{yaml}"
        );
    }

    #[test]
    fn test_telemetry_config_yaml_roundtrip() {
        let resource = HashMap::from([
            (
                "service.name".to_string(),
                AttributeValue::String("my-svc".to_string()),
            ),
            ("enabled".to_string(), AttributeValue::Bool(true)),
            ("replica".to_string(), AttributeValue::I64(3)),
        ]);

        let config = TelemetryConfig {
            resource,
            ..Default::default()
        };

        let yaml = serde_yaml::to_string(&config).expect("serialize to YAML");
        let back: TelemetryConfig = serde_yaml::from_str(&yaml).expect("deserialize from YAML");

        assert_eq!(config.resource, back.resource);
    }

    #[test]
    fn test_attribute_value_json_schema_is_untagged() {
        // The JSON schema for AttributeValue should describe the actual
        // serialized format (plain scalars and arrays), not an externally-tagged
        // enum like {"String": "value"} or {"Bool": true}.
        let schema = schemars::schema_for!(AttributeValue);
        let json = serde_json::to_string_pretty(&schema).unwrap();

        // An externally-tagged enum schema would contain variant names as
        // property keys. The untagged schema should use oneOf with primitive types.
        assert!(
            !json.contains(r#""String""#),
            "Schema should not contain externally-tagged 'String' variant.\nSchema:\n{json}"
        );
        assert!(
            !json.contains(r#""Bool""#),
            "Schema should not contain externally-tagged 'Bool' variant.\nSchema:\n{json}"
        );
        assert!(
            !json.contains(r#""I64""#),
            "Schema should not contain externally-tagged 'I64' variant.\nSchema:\n{json}"
        );
        assert!(
            !json.contains(r#""F64""#),
            "Schema should not contain externally-tagged 'F64' variant.\nSchema:\n{json}"
        );
        assert!(
            !json.contains(r#""Array""#),
            "Schema should not contain externally-tagged 'Array' variant.\nSchema:\n{json}"
        );

        // Should have anyOf/oneOf for the union of types
        assert!(
            json.contains("anyOf") || json.contains("oneOf"),
            "Schema should use anyOf/oneOf for untagged union.\nSchema:\n{json}"
        );
    }

    #[test]
    fn test_attribute_value_array_json_schema_is_untagged() {
        // Same check for AttributeValueArray -- schema should describe bare
        // arrays of primitives, not externally-tagged objects like {"Bool": [...]}.
        let schema = schemars::schema_for!(AttributeValueArray);
        let json = serde_json::to_string_pretty(&schema).unwrap();

        // Externally-tagged schemas use "required": ["Bool"] etc. as object
        // property wrappers. The untagged schema should have none of these.
        assert!(
            !json.contains(r#""required""#),
            "Schema should not contain 'required' property keys from tagged variants.\nSchema:\n{json}"
        );

        // For an untagged array enum, we expect anyOf/oneOf with array types
        assert!(
            json.contains("anyOf") || json.contains("oneOf"),
            "Schema should use anyOf/oneOf for untagged union.\nSchema:\n{json}"
        );
    }
}
