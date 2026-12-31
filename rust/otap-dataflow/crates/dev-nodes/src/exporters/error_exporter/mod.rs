// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = ERROR_EXPORTER_URN,
    target = "otel.exporter.error",
);

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::config::ExporterConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error;
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory};
use otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES;
use otel_arrow_dfe_otap::metrics::{ErrorWithOutcome, ExporterMetrics};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_telemetry::attributes::AttributeEnum;
use otel_arrow_dfe_telemetry::common_attributes::ErrorType;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::sync::Arc;

/// The URN for the error exporter.
pub const ERROR_EXPORTER_URN: &str = "urn:otel:exporter:error";

/// The error exporter is an exporter that does nothing (like
/// noop_exporter) but returns a NACK with a configurable message.
struct ErrorExporter {
    message: String,
    error_type: Option<ErrorType>,
    metrics: ExporterMetrics,
}

/// Configuration for the error exporter.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorExporterConfig {
    /// The error message.
    pub message: String,
    /// Shared `error.type` recorded for every rejected attempt.
    ///
    /// When absent, attempts are recorded as unclassified failures.
    #[serde(
        default,
        deserialize_with = "deserialize_error_type",
        serialize_with = "serialize_error_type",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_type: Option<ErrorType>,
}

/// Parses an `error.type` value using its wire form, such as `resource_exhausted` or `_OTHER`.
fn deserialize_error_type<'de, D>(deserializer: D) -> Result<Option<ErrorType>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(value) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    ErrorType::ALL
        .into_iter()
        .find(|error_type| error_type.as_str() == value)
        .map(Some)
        .ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown error_type `{value}`, expected one of: {}",
                ErrorType::VARIANTS.join(", ")
            ))
        })
}

fn serialize_error_type<S>(error_type: &Option<ErrorType>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match error_type {
        Some(error_type) => serializer.serialize_some(error_type.as_str()),
        None => serializer.serialize_none(),
    }
}

/// Declare the Error Exporter as a local exporter factory.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Exporter)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
pub static ERROR_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: ERROR_EXPORTER_URN,
    create: ErrorExporter::create_exporter,
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<ErrorExporterConfig>,
};

impl ErrorExporter {
    fn create_exporter(
        pipeline: PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        exporter_config: &ExporterConfig,
        _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<ExporterWrapper<OtapPdata>, otel_arrow_dfe_config::error::Error> {
        let config: ErrorExporterConfig = serde_json::from_value(node_config.config.clone())
            .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!("Failed to parse error-exporter configuration: {e}"),
            })?;

        let exporter = ErrorExporter::from_config(&pipeline, config);

        Ok(ExporterWrapper::local(
            exporter,
            node,
            node_config,
            exporter_config,
        ))
    }

    fn from_config(pipeline: &PipelineContext, config: ErrorExporterConfig) -> Self {
        Self {
            message: config.message,
            error_type: config.error_type,
            metrics: ExporterMetrics::register(pipeline),
        }
    }

    /// Records one rejected export attempt with the configured error type.
    fn record_rejection(&mut self, signal: SignalType) {
        let attempt = self.metrics.attempt(signal);
        let error: ErrorWithOutcome<()> = match self.error_type {
            Some(error_type) => attempt.error(error_type, ()),
            None => attempt.failed(()),
        };
        let completed = attempt.complete::<(), ()>(Err(error));
        _ = self.metrics.record(completed);
    }
}

#[async_trait(?Send)]
impl Exporter<OtapPdata> for ErrorExporter {
    async fn start(
        mut self: Box<Self>,
        mut msg_chan: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        loop {
            match msg_chan.recv().await? {
                Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                }) => {
                    _ = self.metrics.report(&mut metrics_reporter);
                }
                Message::Control(NodeControlMsg::Shutdown { deadline, .. }) => {
                    return Ok(TerminalState::new(
                        deadline,
                        self.metrics.terminal_snapshots(),
                    ));
                }
                Message::PData(data) => {
                    self.record_rejection(data.signal_type());
                    effect_handler
                        .notify_nack(NackMsg::new(&self.message, data))
                        .await?;
                }
                _ => {
                    // do nothing
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::testing::test_pipeline_ctx_with_interests;
    use otel_arrow_dfe_otap::testing::{
        test_exporter_no_subscription, test_exporter_with_subscription,
    };
    use serde_json::json;

    #[test]
    fn test_error_exporter_no_subscription() {
        test_exporter_no_subscription(&ERROR_EXPORTER, json!({"message": "Test error"}));
    }

    #[test]
    fn test_error_exporter_with_subscription() {
        let config = json!({"message": "THIS specific error"});
        test_exporter_with_subscription(
            &ERROR_EXPORTER,
            config.clone(),
            Interests::NACKS,
            Interests::NACKS,
        );
        test_exporter_with_subscription(
            &ERROR_EXPORTER,
            config.clone(),
            Interests::NACKS,
            Interests::NACKS | Interests::RETURN_DATA,
        );
        test_exporter_with_subscription(
            &ERROR_EXPORTER,
            config,
            Interests::ACKS,
            Interests::empty(),
        );
    }

    fn new_exporter(error_type: Option<ErrorType>) -> ErrorExporter {
        let (pipeline, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        ErrorExporter::from_config(
            &pipeline,
            ErrorExporterConfig {
                message: "forced".to_owned(),
                error_type,
            },
        )
    }

    /// Returns `(outcome, error.type, messages)` for each touched attempt bucket.
    fn attempted(exporter: &mut ErrorExporter) -> Vec<(&'static str, Option<&'static str>, u64)> {
        exporter
            .metrics
            .terminal_snapshots()
            .into_iter()
            .filter(|snapshot| snapshot.descriptor().name == "exporter.attempted")
            .map(|snapshot| {
                let messages = snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|metric| metric.name == "messages")
                    .expect("messages metric");
                (
                    snapshot
                        .measurement_attribute_value("outcome")
                        .expect("outcome attribute"),
                    snapshot.measurement_attribute_value("error.type"),
                    snapshot.get_metrics()[messages].to_u64_lossy(),
                )
            })
            .collect()
    }

    /// Scenario: the config names shared error types by their wire values,
    /// including `_OTHER`, or names an unknown value.
    /// Guarantees: wire values parse to the matching category, omission means
    /// unclassified, and unknown values fail config validation.
    #[test]
    fn config_parses_error_type_wire_values() {
        let parse = |config| serde_json::from_value::<ErrorExporterConfig>(config);
        assert_eq!(
            parse(json!({"message": "m", "error_type": "resource_exhausted"}))
                .expect("valid error type")
                .error_type,
            Some(ErrorType::ResourceExhausted)
        );
        assert_eq!(
            parse(json!({"message": "m", "error_type": "_OTHER"}))
                .expect("valid error type")
                .error_type,
            Some(ErrorType::Other)
        );
        assert_eq!(
            parse(json!({"message": "m"}))
                .expect("valid config")
                .error_type,
            None
        );
        let error = parse(json!({"message": "m", "error_type": "ResourceExhausted"}))
            .expect_err("unknown error type");
        assert!(
            error
                .to_string()
                .contains("unknown error_type `ResourceExhausted`")
        );
    }

    /// Scenario: rejected messages are recorded with a refused category, a
    /// failure category, and no configured category.
    /// Guarantees: `exporter.attempted` renders the configured `error.type`
    /// with its fixed outcome, and omits `error.type` when unclassified.
    #[test]
    fn rejections_record_configured_error_type() {
        let mut exhausted = new_exporter(Some(ErrorType::ResourceExhausted));
        exhausted.record_rejection(SignalType::Logs);
        exhausted.record_rejection(SignalType::Logs);
        assert_eq!(
            attempted(&mut exhausted),
            vec![("refused", Some("resource_exhausted"), 2)]
        );

        let mut timeout = new_exporter(Some(ErrorType::Timeout));
        timeout.record_rejection(SignalType::Traces);
        assert_eq!(
            attempted(&mut timeout),
            vec![("failure", Some("timeout"), 1)]
        );

        let mut unclassified = new_exporter(None);
        unclassified.record_rejection(SignalType::Metrics);
        assert_eq!(attempted(&mut unclassified), vec![("failure", None, 1)]);
    }
}
