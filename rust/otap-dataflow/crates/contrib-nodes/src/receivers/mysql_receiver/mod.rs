// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Opt-in Oracle MySQL 8.4 receiver using the shared database polling runtime.
//!
//! Configuration/query validation performs no I/O. Construction requires a local
//! authentication capability and a checked process profile before acquiring
//! source ownership. See README for driver limitations and release gates.

mod adapter;
mod config;
mod error;
pub mod execution;
mod query;
pub mod result;
mod session;
pub mod value;
mod worker;

use linkme::distributed_slice;
use otel_arrow_dfe_config::{error::Error as ConfigError, node::NodeUserConfig};
use otel_arrow_dfe_engine::{
    ReceiverFactory,
    capability::{auth::basic_auth_provider::BasicAuthProvider, registry::Capabilities},
    config::ReceiverConfig,
    context::PipelineContext,
    memory_limiter::LocalReceiverAdmissionState,
    node::NodeId,
    receiver::ReceiverWrapper,
};
use otel_arrow_dfe_otap::{OTAP_RECEIVER_FACTORIES, pdata::OtapPdata};
use otel_arrow_dfe_scraper::{
    CheckpointStore, DatabaseReceiver, DatabaseReceiverMetrics, LeaseError, SourceBinding,
};
use serde::Deserialize;
use serde_json::Value;
use std::{path::Path, sync::Arc};

pub use adapter::{MySqlAdapter, MySqlAdapterError, MySqlCancellation};
pub use config::{MySqlConnectionConfig, MySqlReceiverConfig};
pub use error::MySqlConfigError;
pub use query::{MySqlParameter, MySqlQueryPlan};
pub use session::{MySqlSession, MySqlSessionError, validate_mysql_process_configuration};
use worker::MySqlWorker;
pub use worker::{MySqlOperation, MySqlWorkerError};

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = MYSQL_RECEIVER_URN,
    target = "otel.receiver.mysql",
);

/// Stable component identifier for the opt-in MySQL receiver.
pub const MYSQL_RECEIVER_URN: &str = "urn:otel:receiver:mysql";

/// Registers the local MySQL receiver without selecting a crypto provider.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
pub static MYSQL_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: MYSQL_RECEIVER_URN,
    create,
    validate_config: validate,
    context_declarations: None,
    work_coordinators: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
};

fn invalid_config(error: impl Into<String>) -> ConfigError {
    ConfigError::InvalidUserConfig {
        error: error.into(),
    }
}

fn parse(value: &Value) -> Result<MySqlReceiverConfig, ConfigError> {
    MySqlReceiverConfig::deserialize(value).map_err(|_| {
        invalid_config(
            "mysql: invalid configuration; check required fields, names, types and bounds",
        )
    })
}

fn validate(value: &Value) -> Result<(), ConfigError> {
    MySqlQueryPlan::prepare(&parse(value)?)
        .map(|_| ())
        .map_err(|error| invalid_config(error.to_string()))
}

fn create(
    pipeline: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    capabilities: &Capabilities,
) -> Result<ReceiverWrapper<OtapPdata>, ConfigError> {
    if pipeline.num_cores() != 1 {
        return Err(invalid_config(
            "mysql requires a single-core source pipeline",
        ));
    }
    let credentials = capabilities
        .require_local::<BasicAuthProvider>()
        .map_err(|_| {
            invalid_config("mysql requires an unconsumed local basic_auth_provider binding")
        })?;
    let adapter = MySqlAdapter::new(parse(&node_config.config)?, credentials)
        .map_err(|error| invalid_config(error.to_string()))?;
    validate_mysql_process_configuration().map_err(|error| invalid_config(error.to_string()))?;

    let config = adapter.config();
    let query = adapter.plan().query().clone();
    let checkpoint = config.checkpoint();
    let store = CheckpointStore::new(
        Path::new(&checkpoint.directory),
        pipeline.pipeline_group_id().as_ref(),
        pipeline.pipeline_id().as_ref(),
        receiver_config.name.as_ref(),
        config.source_id(),
        adapter.plan().config_fingerprint().to_owned(),
    );
    let source = SourceBinding::acquire_for_source(store, adapter.plan().logical_source_id.clone())
        .map_err(source_lease_error)?;
    let backoff = checkpoint.nack_backoff;
    let failures = checkpoint.max_consecutive_failures;
    let admission =
        LocalReceiverAdmissionState::from_process_state(&pipeline.memory_pressure_state());
    let metrics = DatabaseReceiverMetrics::register(&pipeline);
    Ok(ReceiverWrapper::local(
        DatabaseReceiver::new(
            adapter,
            query,
            source,
            backoff,
            failures,
            admission,
            Some(metrics),
        ),
        node,
        node_config,
        receiver_config,
    ))
}

fn source_lease_error(error: LeaseError) -> ConfigError {
    invalid_config(match error {
        LeaseError::AlreadyOwned => {
            "another database receiver already owns this MySQL checkpoint source".into()
        }
        LeaseError::Unavailable => "MySQL checkpoint lease registry is unavailable".into(),
        LeaseError::InvalidPath { .. } => "MySQL checkpoint lease path is invalid".into(),
        LeaseError::InvalidGeneration { .. } => {
            "MySQL checkpoint lease generation is invalid".into()
        }
        LeaseError::GenerationOverflow { .. } => {
            "MySQL checkpoint lease generation overflowed".into()
        }
        LeaseError::Io { source, .. } => format!(
            "MySQL checkpoint lease I/O failed (kind {:?}, OS {:?})",
            source.kind(),
            source.raw_os_error(),
        ),
    })
}

#[cfg(test)]
mod factory_tests;

#[cfg(test)]
mod tests;
