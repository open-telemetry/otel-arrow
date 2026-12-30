// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Testing helpers for the internal telemetry system.

use crate::attributes::AttributeValue;
use crate::entity::ScopeAttribute;
#[cfg(any(test, feature = "testing"))]
use crate::metrics::{MeasurementMetricSet, MeasurementMetricSetHandler};
use crate::metrics::{MetricSet, MetricSetHandler};
use crate::registry::{EntityKey, TelemetryRegistryHandle};
use otel_arrow_dfe_telemetry_macros::entity;
use std::fmt::Debug;

/// An entity for tests that do not depend on its type.
#[entity(type = "test")]
pub struct TestEntity {}

/// Registers a new [`TestEntity`] with the given scope attributes.
#[must_use]
pub fn register_test_entity(
    registry: &TelemetryRegistryHandle,
    scope: &[(&'static str, &str)],
) -> EntityKey {
    let scope: Vec<_> = scope
        .iter()
        .map(|(key, value)| ScopeAttribute {
            key,
            brief: "Test attribute",
            value: AttributeValue::String((*value).to_owned()),
        })
        .collect();
    registry.register_entity(TestEntity {}, &scope)
}

/// Registers a metric set on a new [`TestEntity`] with the given scope attributes.
#[must_use]
pub fn register_test_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
    registry: &TelemetryRegistryHandle,
    scope: &[(&'static str, &str)],
) -> MetricSet<T> {
    let entity = register_test_entity(registry, scope);
    registry.register_metric_set_for_entity(entity)
}

/// Registers a metric set with measurement attributes the way release builds do: repeated
/// attribute keys are logged and kept, instead of panicking.
#[cfg(any(test, feature = "testing"))]
#[must_use]
pub fn register_measurement_metric_set_without_debug_checks<
    M: MeasurementMetricSetHandler + Debug + Send + Sync,
>(
    registry: &TelemetryRegistryHandle,
    entity: EntityKey,
) -> MeasurementMetricSet<M> {
    registry.register_measurement_metric_set_with(
        entity,
        crate::attributes::CapturedAttributes::new(),
        false,
    )
}

/// Runs `f` and returns its result with the `error` field of every error named
/// `event_name` that it logged on this thread.
#[cfg(test)]
pub(crate) fn capture_errors<T>(
    event_name: &'static str,
    f: impl FnOnce() -> T,
) -> (T, Vec<String>) {
    capture_events(event_name, tracing::Level::ERROR, "error", f)
}

/// Runs `f` and returns its result with the given field of every event named
/// `event_name` that it logged on this thread. All of them must have the given level.
#[cfg(any(test, feature = "testing"))]
pub fn capture_events<T>(
    event_name: &'static str,
    level: tracing::Level,
    field: &'static str,
    f: impl FnOnce() -> T,
) -> (T, Vec<String>) {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    #[derive(Clone)]
    struct Events {
        event_name: &'static str,
        level: tracing::Level,
        field: &'static str,
        values: Arc<Mutex<Vec<String>>>,
    }

    impl<S: tracing::Subscriber> Layer<S> for Events {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            struct Field<'a>(&'static str, &'a mut Vec<String>);
            impl tracing::field::Visit for Field<'_> {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn Debug) {
                    if field.name() == self.0 {
                        self.1.push(format!("{value:?}"));
                    }
                }
            }
            if event.metadata().name() == self.event_name {
                assert_eq!(*event.metadata().level(), self.level);
                event.record(&mut Field(
                    self.field,
                    &mut self.values.lock().expect("not poisoned"),
                ));
            }
        }
    }

    let events = Events {
        event_name,
        level,
        field,
        values: Arc::default(),
    };
    let subscriber = tracing_subscriber::registry().with(events.clone());
    let result = tracing::subscriber::with_default(subscriber, f);
    let values = events.values.lock().expect("not poisoned").clone();
    (result, values)
}
