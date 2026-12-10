// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validation phase for [`OtelDataflowSpec`].

use crate::engine::{
    ContextPolicyLayer, ENGINE_CONFIG_VERSION_V1, INTERNAL_TELEMETRY_RECEIVER_URN,
    OtelDataflowSpec, ResolvedOtelDataflowSpec, ResolvedPipelineRole,
    SYSTEM_OBSERVABILITY_PIPELINE_ID, SYSTEM_PIPELINE_GROUP_ID,
};
use crate::error::Error;
use crate::policy::{AUTO_CPU_POOL, CoreAllocationStrategy, Policies};

/// Validates that context entries declared at the innermost scope (such as at pipeline or group
/// level) do not shadow entries already declared at a broader scope (such as group or engine).
///
/// `layers` must be ordered from broadest to narrowest scope (engine -> group -> pipeline).
/// The last element is treated as the "current" scope whose entries are checked against all
/// preceding ancestors. If any entry name in the current scope also appears in an ancestor,
/// a validation error is emitted referencing both config paths.
fn validate_context_entry_shadowing(layers: &[ContextPolicyLayer<'_>], errors: &mut Vec<Error>) {
    let Some((current, ancestors)) = layers.split_last() else {
        return;
    };
    let Some(context) = current.context else {
        return;
    };
    for name in context.entries.keys() {
        let previous_path = ancestors.iter().rev().find_map(|layer| {
            layer
                .context
                .is_some_and(|context| context.entries.contains_key(name))
                .then_some(layer.path.as_str())
        });
        if let Some(previous_path) = previous_path {
            errors.push(Error::InvalidUserConfig {
                error: format!(
                    "{}.context.entries.{name} conflicts with visible declaration {previous_path}.context.entries.{name}; context entries cannot shadow one another",
                    current.path
                ),
            });
        }
    }
}

impl OtelDataflowSpec {
    /// Validates the engine configuration and returns a [`Error::InvalidConfiguration`] error
    /// containing all validation errors found in the pipeline groups.
    pub fn validate(&self) -> Result<(), Error> {
        let mut errors = Vec::new();

        if let Some(path) = &self.engine.state_dir
            && let Err(reason) = crate::engine::state_dir::validate_state_dir(path)
        {
            errors.push(Error::InvalidUserConfig {
                error: format!("engine.state_dir {path:?}: {reason}"),
            });
        }

        if self.version != ENGINE_CONFIG_VERSION_V1 {
            errors.push(Error::InvalidUserConfig {
                error: format!(
                    "unsupported engine config version `{}`; expected `{}`",
                    self.version, ENGINE_CONFIG_VERSION_V1
                ),
            });
        }

        errors.extend(
            self.policies
                .validation_errors("policies")
                .into_iter()
                .map(|error| Error::InvalidUserConfig { error }),
        );

        let pools = self.policies.cpu_pools();
        if pools.is_some_and(|pools| pools.contains_key(AUTO_CPU_POOL)) {
            errors.push(Error::InvalidUserConfig {
                error:
                    "policies.resources.cpu_pools.auto is reserved for the built-in remainder pool"
                        .to_owned(),
            });
        }
        let validate_pool_scope = |policies: &Policies,
                                   path: std::fmt::Arguments<'_>,
                                   root: bool,
                                   errors: &mut Vec<Error>| {
            if !root && policies.cpu_pools().is_some() {
                errors.push(Error::InvalidUserConfig {
                    error: format!("{path}.resources.cpu_pools is only supported at top-level policies.resources.cpu_pools"),
                });
            }
            if let Some(pool) = policies
                .resources()
                .and_then(|resources| resources.core_allocation.as_ref())
                .and_then(|allocation| allocation.pool.as_deref())
                && pool != AUTO_CPU_POOL
                && !pools.is_some_and(|pools| pools.contains_key(pool))
            {
                errors.push(Error::InvalidUserConfig {
                    error: format!(
                        "{path}.resources.core_allocation references unknown CPU pool `{pool}`"
                    ),
                });
            }
        };
        validate_pool_scope(&self.policies, format_args!("policies"), true, &mut errors);

        for (topic_name, topic) in &self.topics {
            let path = format!("topics.{topic_name}");
            errors.extend(
                topic
                    .validation_errors(&path)
                    .into_iter()
                    .map(|error| Error::InvalidUserConfig { error }),
            );
        }

        if let Err(e) = self.engine.telemetry.validate() {
            errors.push(e);
        }

        errors.extend(
            self.engine
                .runtime
                .tokio
                .validation_errors("engine.runtime.tokio")
                .into_iter()
                .map(|error| Error::InvalidUserConfig { error }),
        );

        // The observability pipeline is always present (deserialization installs
        // the built-in default when it is omitted). Exactly one internal receiver
        // must own the process-wide log stream and destructive metric-registry
        // drain; zero receivers leave telemetry unconsumed, while multiple
        // receivers would compete for the same data.
        let observability_pipeline = &self.engine.observability.pipeline;
        let internal_receivers = observability_pipeline
            .nodes
            .iter()
            .filter(|(_, node)| node.r#type.as_str() == INTERNAL_TELEMETRY_RECEIVER_URN)
            .collect::<Vec<_>>();
        if internal_receivers.len() != 1 {
            errors.push(Error::InvalidUserConfig {
                error: format!(
                    "engine.observability.pipeline requires exactly one internal telemetry receiver; found {}",
                    internal_receivers.len()
                ),
            });
        } else if let Some((receiver_id, receiver)) = internal_receivers.first() {
            // A direct outgoing edge is not enough: the receiver could feed a
            // processor chain that never reaches an exporter. Reuse the pipeline's
            // iterative pruning to require a complete surviving downstream path.
            let mut pruned_pipeline = observability_pipeline.clone().into_pipeline_config();
            let removed_nodes = pruned_pipeline.remove_unconnected_nodes();
            if removed_nodes
                .iter()
                .any(|(node_id, _)| node_id == *receiver_id)
            {
                errors.push(Error::InvalidUserConfig {
                    error: format!(
                        "internal telemetry receiver '{receiver_id}' must remain connected to a valid downstream path in engine.observability.pipeline"
                    ),
                });
            }
            // Default log providers bypass ITS, so a metrics-only receiver is
            // normally valid. Once any producer routes logs through ITS, however,
            // the sole internal receiver must consume and forward that signal.
            if self.engine.telemetry.routes_logs_through_its()
                && !internal_receiver_logs_enabled(&receiver.config)
            {
                errors.push(Error::InvalidUserConfig {
                    error: format!(
                        "internal telemetry receiver '{receiver_id}' must enable logs while the global, engine, or admin telemetry log provider uses ITS"
                    ),
                });
            }
        }

        if let Some(policies) = &observability_pipeline.policies {
            errors.extend(
                policies
                    .validation_errors("engine.observability.pipeline.policies")
                    .into_iter()
                    .map(|error| Error::InvalidUserConfig { error }),
            );
        }
        if observability_pipeline.nodes.is_empty() {
            errors.push(Error::InvalidUserConfig {
                error: "engine.observability.pipeline.nodes must not be empty".to_owned(),
            });
        } else {
            let pipeline_cfg = observability_pipeline.clone().into_pipeline_config();
            if let Err(e) = pipeline_cfg.validate(
                &SYSTEM_PIPELINE_GROUP_ID.into(),
                &SYSTEM_OBSERVABILITY_PIPELINE_ID.into(),
            ) {
                errors.push(e);
            }
        }

        let has_rate_limiters = |policies: &Policies| {
            policies
                .resources
                .as_ref()
                .and_then(|resources| resources.rate_limiters.as_ref())
                .is_some_and(|rate_limiters| !rate_limiters.is_empty())
        };
        let any_regular_rate_limiter = has_rate_limiters(&self.policies)
            || self.groups.values().any(|pipeline_group| {
                pipeline_group
                    .policies
                    .as_ref()
                    .is_some_and(&has_rate_limiters)
                    || pipeline_group
                        .pipelines
                        .values()
                        .any(|pipeline| pipeline.policies().is_some_and(&has_rate_limiters))
            });
        if any_regular_rate_limiter
            && self
                .policies
                .resources
                .as_ref()
                .and_then(|resources| resources.memory_limiter.as_ref())
                .is_none()
        {
            errors.push(Error::InvalidUserConfig {
                error: "rate limiter policies require policies.resources.memory_limiter so receivers have a process pressure source".to_owned(),
            });
        }

        for (pipeline_group_id, pipeline_group) in &self.groups {
            if pipeline_group_id.as_ref() == SYSTEM_PIPELINE_GROUP_ID {
                errors.push(Error::InvalidUserConfig {
                    error: format!(
                        "groups.{} is reserved for engine-managed pipelines and cannot be configured by users",
                        SYSTEM_PIPELINE_GROUP_ID
                    ),
                });
                continue;
            }
            if let Err(e) = pipeline_group.validate(pipeline_group_id) {
                errors.push(e);
            }
            if let Some(policies) = &pipeline_group.policies {
                validate_pool_scope(
                    policies,
                    format_args!("groups.{pipeline_group_id}.policies"),
                    false,
                    &mut errors,
                );
            }
            if pipeline_group
                .policies
                .as_ref()
                .and_then(|policies| policies.resources.as_ref())
                .and_then(|resources| resources.memory_limiter.as_ref())
                .is_some()
            {
                errors.push(Error::InvalidUserConfig {
                    error: format!(
                        "groups.{pipeline_group_id}.policies.resources.memory_limiter is not supported; configure the process-wide limiter only at top-level policies.resources.memory_limiter"
                    ),
                });
            }
            validate_context_entry_shadowing(
                &self.context_policy_layers(pipeline_group_id, None),
                &mut errors,
            );
            for (pipeline_id, pipeline) in &pipeline_group.pipelines {
                if let Some(policies) = pipeline.policies() {
                    validate_pool_scope(
                        policies,
                        format_args!("groups.{pipeline_group_id}.pipelines.{pipeline_id}.policies"),
                        false,
                        &mut errors,
                    );
                }
                validate_context_entry_shadowing(
                    &self.context_policy_layers(pipeline_group_id, Some(pipeline_id)),
                    &mut errors,
                );
                if pipeline
                    .policies()
                    .and_then(|policies| policies.resources.as_ref())
                    .and_then(|resources| resources.memory_limiter.as_ref())
                    .is_some()
                {
                    errors.push(Error::InvalidUserConfig {
                        error: format!(
                            "groups.{pipeline_group_id}.pipelines.{pipeline_id}.policies.resources.memory_limiter is not supported; configure the process-wide limiter only at top-level policies.resources.memory_limiter"
                        ),
                    });
                }
            }
        }

        if !errors.is_empty() {
            Err(Error::InvalidConfiguration { errors })
        } else {
            Ok(())
        }
    }
}

impl ResolvedOtelDataflowSpec {
    /// Checks for competing claims to the unreserved CPUs after startup overrides and policy inheritance.
    pub fn validate_cpu_pool_allocations(&self) -> Result<(), Error> {
        let mut regular = self
            .pipelines
            .iter()
            .filter(|pipeline| pipeline.role == ResolvedPipelineRole::Regular);
        if let Some(auto) = regular.clone().find(|pipeline| {
            pipeline.policies.resources.core_allocation.pool.as_deref() == Some(AUTO_CPU_POOL)
        }) && let Some(exclusive) = regular.find(|pipeline| {
            let allocation = &pipeline.policies.resources.core_allocation;
            allocation.strategy == CoreAllocationStrategy::CoreCount
                && allocation.count.unwrap_or(0) == 0
        }) {
            return Err(Error::InvalidUserConfig {
                error: format!(
                    "pipeline {}/{}: core_count requesting all unreserved cores conflicts with CPU pool `auto` selected by pipeline {}/{}",
                    exclusive.pipeline_group_id,
                    exclusive.pipeline_id,
                    auto.pipeline_group_id,
                    auto.pipeline_id,
                ),
            });
        }
        Ok(())
    }
}

/// Returns whether an opaque internal telemetry receiver config selects logs.
///
/// The config crate intentionally does not depend on the core-nodes crate's
/// typed receiver configuration. This mirrors its public contract locally:
/// omitting `signals` selects the default `[logs, metrics]`, while an explicit
/// list must contain `logs`. Other shapes are treated as disabled here; normal
/// component validation remains responsible for reporting their schema error.
fn internal_receiver_logs_enabled(config: &serde_json::Value) -> bool {
    match config.as_object().and_then(|config| config.get("signals")) {
        None => true,
        Some(serde_json::Value::Array(signals)) => {
            signals.iter().any(|signal| signal.as_str() == Some("logs"))
        }
        Some(_) => false,
    }
}

#[cfg(test)]
mod cpu_pool_tests {
    use super::OtelDataflowSpec;

    /// Scenario: two YAML declarations give the same CPU pool different sizes.
    /// Guarantees: loading the engine configuration reports the repeated name instead of using the last size.
    #[test]
    fn cpu_pool_duplicate_name_rejected_in_yaml() {
        let error = OtelDataflowSpec::from_yaml(
            "version: otel_dataflow/v1\npolicies:\n  resources:\n    cpu_pools:\n      workers: {size: 1}\n      workers: {size: 2}\n",
        )
        .expect_err("duplicate CPU pool was accepted");
        assert!(
            error.to_string().contains("duplicate CPU pool `workers`"),
            "{error}"
        );
    }

    /// Scenario: two JSON object members declare the same CPU pool with different sizes.
    /// Guarantees: loading the engine configuration reports the repeated name before a map can overwrite it.
    #[test]
    fn cpu_pool_duplicate_name_rejected_in_json() {
        let error = OtelDataflowSpec::from_json(
            r#"{"version":"otel_dataflow/v1","policies":{"resources":{"cpu_pools":{"workers":{"size":1},"workers":{"size":2}}}}}"#,
        )
        .expect_err("duplicate CPU pool was accepted");
        assert!(
            error.to_string().contains("duplicate CPU pool `workers`"),
            "{error}"
        );
    }

    /// Scenario: a declaration uses a reserved name, a non-positive/non-integral size, or a nested scope.
    /// Guarantees: even unused or empty declarations cannot bypass the root-only pool contract.
    #[test]
    fn cpu_pool_declarations_are_root_only_and_exact() {
        for resources in [
            "cpu_pools: {auto: {size: 1}}",
            "cpu_pools: {x: {size: 0}}",
            "cpu_pools: {x: {size: -1}}",
            "cpu_pools: {x: {size: 1.5}}",
        ] {
            let yaml =
                format!("version: otel_dataflow/v1\npolicies:\n  resources:\n    {resources}\n");
            assert!(OtelDataflowSpec::from_yaml(&yaml).is_err(), "{resources}");
        }
        let yaml = "version: otel_dataflow/v1\ngroups:\n  g:\n    policies: {resources: {cpu_pools: {}}}\n    pipelines: {}\n";
        assert!(
            OtelDataflowSpec::from_yaml(yaml)
                .unwrap_err()
                .to_string()
                .contains("groups.g.policies.resources.cpu_pools")
        );
    }

    /// Scenario: a policy requests a missing pool, combines selectors, or uses a pool on the wrong strategy.
    /// Guarantees: configuration validation rejects each form before topology or workers are needed.
    #[test]
    fn cpu_pool_selectors_are_checked_even_without_active_pipelines() {
        for (allocation, reason) in [
            ("{type: core_set, pool: absent}", "unknown CPU pool"),
            ("{type: core_set, pool: auto, set: []}", "exactly one"),
            ("{type: all_cores, pool: auto}", "only valid"),
            ("{type: core_count, count: 1, pool: auto}", "only valid"),
        ] {
            let yaml = format!(
                "version: otel_dataflow/v1\npolicies:\n  resources:\n    core_allocation: {allocation}\n"
            );
            let err = OtelDataflowSpec::from_yaml(&yaml).unwrap_err().to_string();
            assert!(err.contains(reason), "{err}");
        }
    }

    /// Scenario: a group or pipeline declares a local pool catalog or references an unknown pool.
    /// Guarantees: validation identifies the offending scope even when a valid pipeline override hides the group selector.
    #[test]
    fn cpu_pool_nested_declarations_and_unknown_references_report_the_scope() {
        use serde_json::json;
        let base = json!({
            "version": "otel_dataflow/v1",
            "groups": {"g": {"pipelines": {"p": {
                "policies": {"resources": {"core_allocation": {"type": "all_cores"}}},
                "nodes": {"r":{"type":"urn:test:receiver:example"}, "e":{"type":"urn:test:exporter:example"}},
                "connections": [{"from":"r","to":"e"}]
            }}}}
        });
        assert!(OtelDataflowSpec::from_json(&base.to_string()).is_ok());
        for (pointer, path) in [
            ("/groups/g", "groups.g"),
            ("/groups/g/pipelines/p", "groups.g.pipelines.p"),
        ] {
            for (resources, reason) in [
                (
                    json!({"cpu_pools":{}}),
                    "cpu_pools is only supported at top-level",
                ),
                (
                    json!({"core_allocation":{"type":"core_set","pool":"missing"}}),
                    "core_allocation references unknown CPU pool",
                ),
            ] {
                let mut spec = base.clone();
                spec.pointer_mut(pointer).unwrap()["policies"] = json!({"resources":resources});
                let err = OtelDataflowSpec::from_json(&spec.to_string())
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains(&format!("{path}.policies.resources.{reason}")),
                    "{err}"
                );
            }
        }
    }
}
