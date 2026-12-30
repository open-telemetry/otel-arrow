// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The rules for registering a metric set on an entity.

use super::MetricSetRegistry;
use super::otlp::StreamName;
use crate::attributes::AttributeSetHandler;
use crate::descriptor::{MeasurementAttributeDescriptor, MetricsDescriptor};
use crate::entity::{EntityRegistry, Uid};
use crate::otel_error;
use crate::registry::EntityKey;

/// A reason why a metric set should not be registered. Unless the entity is missing, the
/// set is exported unchanged in builds that do not panic.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum MetricSetRejection {
    /// Nothing is registered, because nothing would ever remove it.
    #[error("the entity {uid} is not registered")]
    UnregisteredEntity { uid: Uid },
    /// The key stays on both the scope and the data points.
    #[error("the data point attribute `{key}` repeats a scope attribute of the entity")]
    RepeatedScopeKey { key: String },
    /// Every occurrence of the key is kept. Dropping a measurement key would make
    /// distinct data points identical.
    #[error("the data point attribute `{key}` has more than one source")]
    RepeatedItemKey { key: String },
    /// The sets are not merged.
    #[error("the entity already has the metrics {metrics:?} with the same registration attributes")]
    Duplicate { metrics: Vec<String> },
}

/// Reports the problems of a registration: panics if `strict`, and logs an error for
/// each of them otherwise.
///
/// Must be called without the registry lock, because logging may look up entities.
pub(crate) fn report_rejections(
    metric_set: &'static str,
    entity_key: EntityKey,
    rejections: &[MetricSetRejection],
    strict: bool,
) {
    for rejection in rejections {
        assert!(
            !strict,
            "invalid registration of the metric set `{metric_set}`: {rejection}"
        );
        otel_error!(
            "registry.metric_set.invalid",
            metric_set,
            uid = %entity_key.uid(),
            error = %rejection
        );
    }
}

impl MetricSetRegistry {
    /// Checks a metric set that is about to be registered.
    ///
    /// The cost depends on the metric sets of this entity, not on the size of the
    /// registry.
    pub(crate) fn check_registration(
        &self,
        entities: &EntityRegistry,
        entity_key: EntityKey,
        descriptor: &'static MetricsDescriptor,
        measurement_attributes: &'static [MeasurementAttributeDescriptor],
        registration_attributes: &[(String, String)],
    ) -> Vec<MetricSetRejection> {
        let mut rejections = Vec::new();
        let Some(scope) = entities.get(entity_key) else {
            rejections.push(MetricSetRejection::UnregisteredEntity {
                uid: entity_key.uid(),
            });
            return rejections;
        };

        let keys: Vec<&str> = registration_attributes
            .iter()
            .map(|(key, _)| key.as_str())
            .chain(measurement_attributes.iter().map(|attribute| attribute.key))
            .collect();
        for (index, key) in keys.iter().enumerate() {
            let earlier = keys[..index].iter().filter(|other| *other == key).count();
            if earlier == 1 {
                rejections.push(MetricSetRejection::RepeatedItemKey {
                    key: (*key).to_owned(),
                });
            }
            if earlier == 0
                && scope
                    .descriptor()
                    .fields
                    .iter()
                    .any(|field| field.key == *key)
            {
                rejections.push(MetricSetRejection::RepeatedScopeKey {
                    key: (*key).to_owned(),
                });
            }
        }

        let metrics = self.repeated_metrics(entity_key, descriptor, registration_attributes);
        if !metrics.is_empty() {
            rejections.push(MetricSetRejection::Duplicate { metrics });
        }
        rejections
    }

    /// Returns the full names of the metrics that the entity already has with the same
    /// registration attributes. Like the exporter, this ignores the case of names.
    fn repeated_metrics(
        &self,
        entity_key: EntityKey,
        descriptor: &'static MetricsDescriptor,
        registration_attributes: &[(String, String)],
    ) -> Vec<String> {
        let attributes = sorted(registration_attributes);
        let registered: Vec<StreamName<'_>> = self
            .by_entity
            .get(&entity_key)
            .into_iter()
            .flatten()
            .filter_map(|metrics_key| self.metrics.get(*metrics_key))
            .filter(|entry| sorted(&entry.registration_attributes) == attributes)
            .flat_map(|entry| metric_names(entry.metrics_descriptor))
            .collect();
        metric_names(descriptor)
            .filter(|name| {
                registered
                    .iter()
                    .any(|other| other.eq_ignore_ascii_case(*name))
            })
            .map(|name| name.to_string())
            .collect()
    }
}

fn metric_names(
    descriptor: &'static MetricsDescriptor,
) -> impl Iterator<Item = StreamName<'static>> {
    descriptor
        .metrics
        .iter()
        .map(|field| StreamName::from_descriptor(descriptor.name, field.name))
}

/// The order of attributes does not distinguish data points.
fn sorted(attributes: &[(String, String)]) -> Vec<&(String, String)> {
    let mut attributes: Vec<_> = attributes.iter().collect();
    attributes.sort_unstable();
    attributes
}

#[cfg(test)]
mod tests;
