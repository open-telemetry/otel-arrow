// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Extension declaration scopes, controller-owned hosts, and inherited providers.
//!
//! Extensions declared at engine or pipeline-group scope are hosted once by the
//! controller. Pipelines receive immutable registrations for the shared
//! providers visible from their declaration scope.

mod host;
mod registry;
mod supervisor;

pub use host::ExtensionHostRuntimePolicy;
pub use registry::{ExtensionScopeRegistry, InheritedExtensionRegistrations};
pub use supervisor::{PreparedExtensionScopeSupervisor, RunningExtensionScopeSupervisor};

/// Keep the fixed set of host and provider identities alive until the controller
/// has drained queued logs. The registry deduplicates these references with the
/// hosts' own registrations; no metrics or provider instances are retained.
#[must_use]
pub fn retain_log_entities(
    controller: &crate::context::ControllerContext,
    config: &otel_arrow_dfe_config::engine::OtelDataflowSpec,
) -> Vec<crate::entity_context::EntityTelemetryGuard> {
    use crate::extension::wrapper::ExtensionVariant;

    let mut guards = Vec::new();
    let mut retain =
        |context: crate::context::ExtensionContext,
         extensions: &otel_arrow_dfe_config::pipeline::PipelineExtensions| {
            let guard = context.scope_telemetry_guard();
            for (id, _) in extensions.iter() {
                let key = context.register_extension_entity(id.clone(), ExtensionVariant::Shared);
                guard.handle().track_entity(key);
            }
            guards.push(guard);
        };
    if !config.extensions.is_empty() {
        retain(controller.engine_extension_context(), &config.extensions);
    }
    for (id, group) in &config.groups {
        if !group.extensions.is_empty() {
            retain(
                controller.pipeline_group_extension_context(id.clone()),
                &group.extensions,
            );
        }
    }
    guards
}
