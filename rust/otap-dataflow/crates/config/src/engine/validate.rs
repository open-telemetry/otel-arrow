// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validation phase for [`OtelDataflowSpec`].

use crate::engine::{
    ContextPolicyLayer, ENGINE_CONFIG_VERSION_V1, ExtensionScopeLayer,
    INTERNAL_TELEMETRY_RECEIVER_URN, OtelDataflowSpec, SYSTEM_OBSERVABILITY_PIPELINE_ID,
    SYSTEM_PIPELINE_GROUP_ID,
};
use crate::error::Error;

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

/// Validates that extensions declared at the innermost scope (group or pipeline) do not shadow
/// extensions already declared at a broader visible scope (engine or group).
///
/// `layers` must be ordered from broadest to narrowest scope (engine -> group -> pipeline).
fn validate_extension_shadowing(layers: &[ExtensionScopeLayer<'_>], errors: &mut Vec<Error>) {
    let Some((current, ancestors)) = layers.split_last() else {
        return;
    };
    let mut names: Vec<_> = current.extensions.keys().collect();
    names.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
    for name in names {
        let previous_path = ancestors.iter().rev().find_map(|layer| {
            layer
                .extensions
                .contains_key(name.as_ref())
                .then_some(layer.path.as_str())
        });
        if let Some(previous_path) = previous_path {
            errors.push(Error::InvalidUserConfig {
                error: format!(
                    "{}.{name} conflicts with visible declaration {previous_path}.{name}; extensions cannot shadow one another",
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

        let has_rate_limiters = |policies: &crate::policy::Policies| {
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
            if let Err(e) =
                pipeline_group.validate_with_engine_extensions(pipeline_group_id, &self.extensions)
            {
                errors.push(e);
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
            validate_extension_shadowing(
                &self.extension_scope_layers(pipeline_group_id, None),
                &mut errors,
            );
            for (pipeline_id, pipeline) in &pipeline_group.pipelines {
                validate_context_entry_shadowing(
                    &self.context_policy_layers(pipeline_group_id, Some(pipeline_id)),
                    &mut errors,
                );
                validate_extension_shadowing(
                    &self.extension_scope_layers(pipeline_group_id, Some(pipeline_id)),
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
