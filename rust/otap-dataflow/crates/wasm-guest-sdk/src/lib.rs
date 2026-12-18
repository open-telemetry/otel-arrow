// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Guest-side SDK for the experimental OTAP dataflow WASM plugin contract.
//!
//! The default `guest` feature generates bindings for the embedded WIT contract.
//! Plugins should implement `Plugin` and `Lifecycle`, then invoke `export_plugin!`.
//! Hosts can disable default features to use only the ABI version constant.

#![allow(unexpected_cfgs)]

/// Generated bindings for the SDK's embedded plugin WIT contract.
#[doc(hidden)]
#[cfg(feature = "guest")]
pub mod bindings {
    wit_bindgen::generate!({
        world: "kernel-processor",
        path: "wit",
        async: true,
        std_feature,
        pub_export_macro: true,
        export_macro_name: "__export_kernel_processor",
    });
}

#[cfg(feature = "guest")]
pub use bindings::{
    exports::otel::otap_dataflow_plugin::lifecycle::InitError,
    exports::otel::otap_dataflow_plugin::processor::Output,
    otel::otap_dataflow_plugin::{
        host_services::{
            LogLevel, OutputInfo, OutputInfoError, get_output_info, register_number_point_interest,
            register_opl_selection_interest,
        },
        otel_kernels::{
            AggregationTemporality, AttrScope, MetricType, NumberPointFields, NumberPointFilter,
            NumberPointMutation, NumberPointSlice, OplNumberPointSelection, Pdata, clone_pdata,
            filter_by_attribute_eq, mutate_number_points, pdata_num_rows,
            prepare_number_point_selection, read_number_points, select_number_points,
        },
    },
};

/// Exact host-services ABI version supported by this SDK.
pub const HOST_SERVICES_ABI_VERSION: u32 = 2;

/// Error returned when plugin configuration cannot be fetched or deserialized.
#[cfg(feature = "guest")]
#[derive(Debug)]
pub enum ConfigError {
    /// The host's shared host-service call budget is exhausted.
    Throttled,
    /// The configuration is invalid JSON or does not match the requested type.
    Deserialize(serde_json::Error),
}

#[cfg(feature = "guest")]
impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Throttled => f.write_str("plugin configuration fetch throttled by the host"),
            Self::Deserialize(error) => write!(f, "invalid plugin configuration: {error}"),
        }
    }
}

#[cfg(feature = "guest")]
impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Throttled => None,
            Self::Deserialize(error) => Some(error),
        }
    }
}

/// Processor behavior implemented by a guest plugin.
#[allow(async_fn_in_trait)]
#[cfg(feature = "guest")]
pub trait Plugin {
    /// Return owned outputs, or an empty list to intentionally drop the input.
    async fn process(data: Pdata) -> Vec<Output>;
}

/// One-time initialization behavior implemented by a guest plugin.
#[allow(async_fn_in_trait)]
#[cfg(feature = "guest")]
pub trait Lifecycle {
    /// Initialize the plugin after the SDK confirms the exact host ABI version.
    async fn initialize() -> Result<(), InitError>;
}

/// Emit a log message through the host telemetry pipeline.
#[cfg(feature = "guest")]
pub async fn log(level: LogLevel, message: String) {
    bindings::otel::otap_dataflow_plugin::host_services::log(level, message).await;
}

/// Add to a bounded, plugin-instance-scoped host counter.
#[cfg(feature = "guest")]
pub async fn counter_add(name: String, value: u64) {
    bindings::otel::otap_dataflow_plugin::host_services::counter_add(name, value).await;
}

/// Fetch and deserialize the plugin-specific JSON configuration.
///
/// Call once during [`Lifecycle::initialize`] and keep the typed result: the
/// configuration is fixed for the instance's lifetime. This call shares a rate
/// limit with [`log`] and [`counter_add`]; exhaustion returns [`ConfigError::Throttled`].
/// An unset configuration is JSON `null`, which can be read as `Option<T>`.
/// Copy-byte budget exhaustion traps rather than returning a configuration error.
#[cfg(feature = "guest")]
pub async fn get_config<T: serde::de::DeserializeOwned>() -> Result<T, ConfigError> {
    let raw = bindings::otel::otap_dataflow_plugin::host_services::get_config().await;
    decode_config(&raw)
}

#[cfg(feature = "guest")]
fn decode_config<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, ConfigError> {
    if raw.is_empty() {
        return Err(ConfigError::Throttled);
    }
    serde_json::from_str(raw).map_err(ConfigError::Deserialize)
}

#[doc(hidden)]
#[cfg(feature = "guest")]
pub mod __private {
    use crate::{HOST_SERVICES_ABI_VERSION, InitError, Lifecycle};

    /// Check the current exact ABI version before invoking plugin initialization.
    pub async fn initialize_plugin<T: Lifecycle>(host_abi_version: u32) -> Result<(), InitError> {
        validate_host_abi_version(host_abi_version)?;
        T::initialize().await
    }

    pub(crate) fn validate_host_abi_version(host_abi_version: u32) -> Result<(), InitError> {
        if host_abi_version != HOST_SERVICES_ABI_VERSION {
            return Err(InitError {
                message: format!(
                    "unsupported host-services ABI version {host_abi_version} (expected {HOST_SERVICES_ABI_VERSION})"
                ),
            });
        }
        Ok(())
    }
}

/// Implement the WIT exports for a type implementing [`Plugin`] and [`Lifecycle`].
///
/// The generated lifecycle export checks that the host ABI is exactly
/// [`HOST_SERVICES_ABI_VERSION`] before calling the plugin's initializer.
#[macro_export]
#[cfg(feature = "guest")]
macro_rules! export_plugin {
    ($plugin:ident) => {
        impl $crate::bindings::exports::otel::otap_dataflow_plugin::processor::Guest
            for $plugin
        {
            async fn process(
                data: $crate::Pdata,
            ) -> Vec<$crate::Output> {
                <$plugin as $crate::Plugin>::process(data).await
            }
        }

        impl $crate::bindings::exports::otel::otap_dataflow_plugin::lifecycle::Guest
            for $plugin
        {
            async fn initialize() -> Result<(), $crate::InitError> {
                let host_abi_version =
                    $crate::bindings::otel::otap_dataflow_plugin::host_services::host_abi_version()
                        .await;
                $crate::__private::initialize_plugin::<$plugin>(host_abi_version).await
            }
        }

        $crate::bindings::__export_kernel_processor!(
            $plugin with_types_in $crate::bindings
        );
    };
}

/// Vectorized OPL User-Defined Operator (UDO) guest SDK (`world wasm-operator`).
///
/// Mutually exclusive with the default `guest` (`kernel-processor`) feature
/// because both worlds export the shared `lifecycle` WIT interface.
#[cfg(all(feature = "operator", not(feature = "guest")))]
pub mod operator {
    /// Generated bindings for the `wasm-operator` WIT world.
    #[doc(hidden)]
    pub mod bindings {
        wit_bindgen::generate!({
            world: "wasm-operator",
            path: "wit",
            async: true,
            std_feature,
            pub_export_macro: true,
            export_macro_name: "__export_wasm_operator",
        });
    }

    pub use bindings::{
        exports::otel::otap_dataflow_plugin::lifecycle::InitError,
        otel::otap_dataflow_plugin::otel_kernels::{NumberPointMutation, NumberPointSlice},
    };

    /// One-time initialization behavior implemented by an OPL WASM operator.
    #[allow(async_fn_in_trait)]
    pub trait OperatorLifecycle {
        /// Initialize operator state after the SDK confirms [`crate::HOST_SERVICES_ABI_VERSION`].
        async fn initialize() -> Result<(), InitError>;
    }

    /// Vectorized `NumberDataPoints` operator behavior implemented by an OPL UDO guest.
    #[allow(async_fn_in_trait)]
    pub trait NumberPointOperator {
        /// Transform a projected columnar slice of matching datapoints and return a mutation plan.
        async fn apply(batch: NumberPointSlice) -> NumberPointMutation;
    }

    /// Fetch and deserialize JSON operator configuration during [`OperatorLifecycle::initialize`].
    pub async fn get_config<T: serde::de::DeserializeOwned>() -> Result<T, String> {
        let raw = bindings::otel::otap_dataflow_plugin::host_services::get_config().await;
        decode_operator_config(&raw)
    }

    pub(crate) fn decode_operator_config<T: serde::de::DeserializeOwned>(
        raw: &str,
    ) -> Result<T, String> {
        if raw.is_empty() {
            return Err("operator configuration fetch throttled by the host".into());
        }
        serde_json::from_str(raw).map_err(|e| format!("invalid operator configuration: {e}"))
    }

    #[doc(hidden)]
    pub async fn initialize_operator<T: OperatorLifecycle>(
        host_abi_version: u32,
    ) -> Result<(), InitError> {
        if host_abi_version != crate::HOST_SERVICES_ABI_VERSION {
            return Err(InitError {
                message: format!(
                    "unsupported host-services ABI version {host_abi_version} (expected {})",
                    crate::HOST_SERVICES_ABI_VERSION
                ),
            });
        }
        T::initialize().await
    }
}

/// Implement the `wasm-operator` WIT exports for a type implementing
/// [`operator::NumberPointOperator`] and [`operator::OperatorLifecycle`].
#[macro_export]
#[cfg(all(feature = "operator", not(feature = "guest")))]
macro_rules! export_number_point_operator {
    ($op:ident) => {
        impl $crate::operator::bindings::exports::otel::otap_dataflow_plugin::number_point_operator::Guest
            for $op
        {
            async fn apply(
                batch: $crate::operator::NumberPointSlice,
            ) -> $crate::operator::NumberPointMutation {
                <$op as $crate::operator::NumberPointOperator>::apply(batch).await
            }
        }

        impl $crate::operator::bindings::exports::otel::otap_dataflow_plugin::lifecycle::Guest
            for $op
        {
            async fn initialize() -> Result<(), $crate::operator::InitError> {
                let host_abi_version =
                    $crate::operator::bindings::otel::otap_dataflow_plugin::host_services::host_abi_version()
                        .await;
                $crate::operator::initialize_operator::<$op>(host_abi_version).await
            }
        }

        $crate::operator::bindings::__export_wasm_operator!(
            $op with_types_in $crate::operator::bindings
        );
    };
}

#[cfg(all(test, feature = "guest"))]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use serde::Deserialize;

    struct ExportFixture;

    impl Plugin for ExportFixture {
        /// Scenario: An exported plugin counts rows using only the SDK's public API.
        /// Guarantees: Borrowing pdata for an async row count compiles without generated binding paths.
        async fn process(data: Pdata) -> Vec<Output> {
            let rows: u32 = pdata_num_rows(&data).await;
            if rows > 0 {
                vec![Output { port: None, data }]
            } else {
                Vec::new()
            }
        }
    }

    impl Lifecycle for ExportFixture {
        async fn initialize() -> Result<(), InitError> {
            Ok(())
        }
    }

    export_plugin!(ExportFixture);

    #[derive(Debug, Deserialize, PartialEq)]
    struct TestConfig {
        enabled: bool,
    }

    /// Scenario: Valid JSON is decoded into the requested plugin config type.
    /// Guarantees: `get_config`'s deserialization path produces typed values without changing fields.
    #[test]
    fn config_json_deserializes_to_requested_type() {
        let config: TestConfig = decode_config(r#"{"enabled":true}"#).expect("valid plugin config");
        assert_eq!(config, TestConfig { enabled: true });
    }

    /// Scenario: The host represents an unset plugin configuration as JSON `null`.
    /// Guarantees: Plugins can deserialize absent optional configuration without treating it as malformed JSON.
    #[test]
    fn null_config_deserializes_as_none() {
        let config: Option<TestConfig> = decode_config("null").expect("null optional config");
        assert_eq!(config, None);
    }

    /// Scenario: Plugin configuration contains JSON that does not match its declared Rust type.
    /// Guarantees: The SDK returns the serde JSON error instead of silently constructing partial configuration.
    #[test]
    fn config_json_returns_error_for_mismatched_type() {
        assert!(matches!(
            decode_config::<TestConfig>(r#"{"enabled":"yes"}"#),
            Err(ConfigError::Deserialize(_))
        ));
    }

    /// Scenario: The host returns its empty-string sentinel after throttling a config read.
    /// Guarantees: Even optional config reports throttling rather than a JSON error or absent config.
    #[test]
    fn empty_config_reports_throttling() {
        assert!(matches!(
            decode_config::<Option<TestConfig>>(""),
            Err(ConfigError::Throttled)
        ));
    }

    /// Scenario: The host returns nonempty input that is not a valid JSON value.
    /// Guarantees: Malformed and whitespace-only config remain deserialization errors, not throttling.
    #[test]
    fn malformed_config_reports_deserialization_error() {
        for raw in ["{", " \n", r#""""#] {
            assert!(matches!(
                decode_config::<TestConfig>(raw),
                Err(ConfigError::Deserialize(_))
            ));
        }
    }

    /// Scenario: The host reports a version adjacent to the SDK's required ABI version.
    /// Guarantees: Initialization accepts only exact ABI version 2 and rejects both older and newer versions.
    #[test]
    fn host_abi_version_requires_exact_match() {
        for version in [HOST_SERVICES_ABI_VERSION - 1, HOST_SERVICES_ABI_VERSION + 1] {
            let error = __private::validate_host_abi_version(version)
                .expect_err("non-matching ABI must be rejected");
            assert!(
                error
                    .message
                    .contains("unsupported host-services ABI version")
            );
        }
        assert!(__private::validate_host_abi_version(HOST_SERVICES_ABI_VERSION).is_ok());
    }
}

#[cfg(all(test, feature = "operator", not(feature = "guest")))]
#[allow(unsafe_code)]
mod operator_tests {
    use super::operator::*;
    use crate::export_number_point_operator;
    use serde::Deserialize;

    struct OperatorFixture;

    impl OperatorLifecycle for OperatorFixture {
        async fn initialize() -> Result<(), InitError> {
            Ok(())
        }
    }

    impl NumberPointOperator for OperatorFixture {
        async fn apply(batch: NumberPointSlice) -> NumberPointMutation {
            NumberPointMutation {
                row_indices: batch.row_indices,
                keep: None,
                start_time_unix_nano: None,
                value_kind: None,
                value_bits: None,
            }
        }
    }

    export_number_point_operator!(OperatorFixture);

    #[derive(Debug, Deserialize, PartialEq)]
    struct OpCfg {
        max_series: usize,
    }

    #[test]
    fn operator_config_decoding_handles_valid_null_and_errors() {
        let cfg: OpCfg = decode_operator_config(r#"{"max_series":42}"#).expect("valid config");
        assert_eq!(cfg, OpCfg { max_series: 42 });

        let none: Option<OpCfg> = decode_operator_config("null").expect("null optional config");
        assert_eq!(none, None);

        assert!(
            decode_operator_config::<Option<OpCfg>>("")
                .expect_err("throttled")
                .contains("throttled")
        );
        assert!(decode_operator_config::<OpCfg>(r#"{"max_series":"bad"}"#).is_err());
    }
}
