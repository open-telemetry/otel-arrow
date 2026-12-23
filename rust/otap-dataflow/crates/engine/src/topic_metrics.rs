// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Topic-level metrics for balanced consumer groups and broadcast rings.
//!
//! Unlike per-subscriber metrics (which live on each `topic_receiver` node),
//! balanced queue occupancy/capacity and broadcast ring retention/capacity are
//! shared across pipelines and workers. [`TopicMetricsMonitor`] samples them
//! once per reporting tick from the controller's `engine-metrics` task so each
//! topic ring and balanced consumer group emits a single canonical series.

use crate::attributes::{TopicAttributeSet, TopicBalancedGroupAttributeSet};
use crate::topic::TopicHandle;
use otel_arrow_dfe_config::{SubscriptionGroupName, TopicName};
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::Gauge;
use otel_arrow_dfe_telemetry::metrics::MetricSet;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::metric_set;
use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Instant;

/// Queue occupancy and capacity for one balanced topic consumer group.
#[metric_set(name = "topic.balanced")]
#[derive(Debug, Default, Clone)]
pub struct TopicBalancedMetrics {
    /// Messages currently buffered in the shared consumer-group queue.
    #[metric(unit = "{message}")]
    pub queue_depth: Gauge<u64>,
    /// Effective limit on buffered messages for this consumer group.
    #[metric(unit = "{message}")]
    pub capacity: Gauge<u64>,
}

/// Retained slot occupancy and actual ring size for one broadcast topic ring.
#[metric_set(name = "topic.broadcast")]
#[derive(Debug, Default, Clone)]
pub struct TopicBroadcastMetrics {
    /// Occupied ring slots, including already-consumed messages.
    #[metric(unit = "{message}")]
    pub retained_messages: Gauge<u64>,
    /// Actual ring size after power-of-two alignment.
    #[metric(unit = "{message}")]
    pub capacity: Gauge<u64>,
}

/// Samples and reports topic-wide balanced-group and broadcast-ring gauges.
pub struct TopicMetricsMonitor<T: Send + Sync + 'static> {
    registry: TelemetryRegistryHandle,
    reporter: MetricsReporter,
    topics: Vec<TopicHandle<T>>,
    balanced_groups: HashMap<(TopicName, SubscriptionGroupName), MetricSet<TopicBalancedMetrics>>,
    broadcast_rings: HashMap<TopicName, MetricSet<TopicBroadcastMetrics>>,
}

impl<T: Send + Sync + 'static> TopicMetricsMonitor<T> {
    /// Creates a new monitor for the provided topic handles.
    #[must_use]
    pub fn new(
        registry: TelemetryRegistryHandle,
        reporter: MetricsReporter,
        topics: Vec<TopicHandle<T>>,
    ) -> Self {
        Self {
            registry,
            reporter,
            topics,
            balanced_groups: HashMap::new(),
            broadcast_rings: HashMap::new(),
        }
    }

    /// Samples current queue depth, capacity, and broadcast ring retention for all tracked topics.
    pub fn update(&mut self) {
        for topic in &self.topics {
            let Some(snapshot) = topic.metrics_snapshot() else {
                continue;
            };
            let topic_name = topic.name();

            for group_snap in snapshot.balanced_groups {
                let key = (topic_name.clone(), group_snap.group.clone());
                let metrics = self.balanced_groups.entry(key).or_insert_with(|| {
                    self.registry.register_metric_set::<TopicBalancedMetrics>(
                        TopicBalancedGroupAttributeSet {
                            topic: Cow::Owned(topic_name.to_string()),
                            group: Cow::Owned(group_snap.group.to_string()),
                        },
                    )
                });
                metrics.queue_depth.set(group_snap.queue_depth as u64);
                metrics.capacity.set(group_snap.capacity as u64);
            }

            if let Some(ring_snap) = snapshot.broadcast {
                let metrics = self
                    .broadcast_rings
                    .entry(topic_name.clone())
                    .or_insert_with(|| {
                        self.registry.register_metric_set::<TopicBroadcastMetrics>(
                            TopicAttributeSet {
                                topic: Cow::Owned(topic_name.to_string()),
                            },
                        )
                    });
                metrics
                    .retained_messages
                    .set(ring_snap.retained_messages as u64);
                metrics.capacity.set(ring_snap.capacity as u64);
            }
        }
    }

    /// Flushes sampled topic metrics to the reporting pipeline.
    pub fn report(&mut self) -> Result<(), TelemetryError> {
        for metrics in self.balanced_groups.values_mut() {
            self.reporter.report(metrics)?;
        }
        for metrics in self.broadcast_rings.values_mut() {
            self.reporter.report(metrics)?;
        }
        Ok(())
    }

    /// Samples and reliably hands off final topic gauges before `deadline`.
    pub async fn finish_reporting_until(
        &mut self,
        deadline: Instant,
    ) -> Result<(), TelemetryError> {
        self.update();
        for metrics in self.balanced_groups.values_mut() {
            let _ = self
                .reporter
                .report_reliably_until(metrics, deadline)
                .await?;
        }
        for metrics in self.broadcast_rings.values_mut() {
            let _ = self
                .reporter
                .report_reliably_until(metrics, deadline)
                .await?;
        }
        self.reporter.flush_until(deadline).await
    }
}

impl<T: Send + Sync + 'static> Drop for TopicMetricsMonitor<T> {
    fn drop(&mut self) {
        for key in self
            .balanced_groups
            .values()
            .map(MetricSet::metric_set_key)
            .chain(self.broadcast_rings.values().map(MetricSet::metric_set_key))
        {
            let _ = self.registry.unregister_metric_set(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topic::{
        SubscriberOptions, SubscriptionMode, TopicBroadcastAckMode, TopicBroadcastOnLagPolicy,
        TopicBroker, TopicOptions,
    };
    use otel_arrow_dfe_telemetry::attributes::AttributeSetHandler;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;
    use std::sync::Arc;

    /// Scenario: A `TopicMetricsMonitor` tracks one balanced topic (with a consumer group after
    /// partial consumption and full drain) and one broadcast topic (3-capacity aligned to 4 slots
    /// after 6 publishes).
    /// Guarantees: `topic.balanced` and `topic.broadcast` export the expected occupancy, capacity,
    /// and entity attributes, update to `0` after draining, and unregister cleanly on drop.
    #[tokio::test]
    async fn topic_metrics_monitor_reports_balanced_and_broadcast_gauges() {
        let registry = TelemetryRegistryHandle::new();
        let (rx, reporter) = MetricsReporter::create_new_and_receiver(32);

        let broker = TopicBroker::<u64>::new();
        let balanced = broker
            .create_in_memory_topic("balanced", TopicOptions::BalancedOnly { capacity: 5 })
            .unwrap();
        let broadcast = broker
            .create_in_memory_topic(
                "broadcast",
                TopicOptions::BroadcastOnly {
                    capacity: 3,
                    on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                    ack_mode: TopicBroadcastAckMode::First,
                },
            )
            .unwrap();

        let mut balanced_sub = balanced
            .subscribe(
                SubscriptionMode::Balanced {
                    group: SubscriptionGroupName::from("workers"),
                },
                SubscriberOptions::default(),
            )
            .unwrap();
        balanced.publish(Arc::new(1)).await.unwrap();
        balanced.publish(Arc::new(2)).await.unwrap();
        let _ = balanced_sub.recv().await.unwrap();

        for i in 1..=6 {
            broadcast.publish(Arc::new(i)).await.unwrap();
        }

        let mut monitor = TopicMetricsMonitor::new(
            registry.clone(),
            reporter,
            vec![balanced.clone(), broadcast.clone()],
        );
        monitor.update();
        monitor.report().expect("metrics channel should be open");

        for snapshot in rx.try_iter() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let batch = registry.drain_metric_export_batch();
        let balanced_set = batch
            .metric_sets
            .iter()
            .find(|s| s.descriptor.name == "topic.balanced")
            .expect("topic.balanced metric set should be exported");
        let bal_idx = |name: &str| {
            balanced_set
                .descriptor
                .metrics
                .iter()
                .position(|f| f.name == name)
                .expect("balanced metric field exists")
        };
        assert_eq!(
            balanced_set.values[bal_idx("queue.depth")],
            MetricValue::U64(1)
        );
        assert_eq!(
            balanced_set.values[bal_idx("capacity")],
            MetricValue::U64(5)
        );
        assert_eq!(
            balanced_set.attributes.schema_name(),
            "topic.balanced.group.attrs"
        );
        let bal_attrs = balanced_set.attributes.attributes_to_string();
        assert!(
            bal_attrs.contains("topic=balanced") && bal_attrs.contains("topic.group=workers"),
            "unexpected balanced group entity attrs: {bal_attrs}"
        );

        let broadcast_set = batch
            .metric_sets
            .iter()
            .find(|s| s.descriptor.name == "topic.broadcast")
            .expect("topic.broadcast metric set should be exported");
        let bcast_idx = |name: &str| {
            broadcast_set
                .descriptor
                .metrics
                .iter()
                .position(|f| f.name == name)
                .expect("broadcast metric field exists")
        };
        assert_eq!(
            broadcast_set.values[bcast_idx("retained.messages")],
            MetricValue::U64(4)
        );
        assert_eq!(
            broadcast_set.values[bcast_idx("capacity")],
            MetricValue::U64(4)
        );
        assert_eq!(broadcast_set.attributes.schema_name(), "topic.attrs");
        let bcast_attrs = broadcast_set.attributes.attributes_to_string();
        assert!(
            bcast_attrs.contains("topic=broadcast"),
            "unexpected broadcast entity attrs: {bcast_attrs}"
        );

        // Drain the remaining balanced message and verify update+report reflects 0 depth.
        let _ = balanced_sub.recv().await.unwrap();
        monitor.update();
        monitor.report().expect("metrics channel should stay open");
        for snapshot in rx.try_iter() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }
        let final_batch = registry.drain_metric_export_batch();
        let final_balanced = final_batch
            .metric_sets
            .iter()
            .find(|s| s.descriptor.name == "topic.balanced")
            .expect("final topic.balanced metric set should be exported");
        let final_depth_idx = final_balanced
            .descriptor
            .metrics
            .iter()
            .position(|f| f.name == "queue.depth")
            .expect("queue.depth field exists");
        assert_eq!(final_balanced.values[final_depth_idx], MetricValue::U64(0));

        let registered_during = registry.metric_set_count();
        assert_eq!(registered_during, 2);
        drop(monitor);
        assert_eq!(registry.metric_set_count(), 0);
    }

    /// Scenario: A `TopicMetricsMonitor` with a running `InternalTelemetrySystem` collector flushes
    /// final metrics via `finish_reporting_until`.
    /// Guarantees: The final `topic.balanced.queue.depth` sample is reliably flushed and visible
    /// in the exported telemetry batch before the deadline.
    #[tokio::test]
    async fn topic_metrics_monitor_finish_reporting_until_flushes_with_collector() {
        let telemetry = otel_arrow_dfe_telemetry::InternalTelemetrySystem::default();
        let registry = telemetry.registry();
        let collector = telemetry.collector();
        let cancel = tokio_util::sync::CancellationToken::new();
        let collector_task = tokio::spawn(collector.run(cancel.clone()));

        let broker = TopicBroker::<u64>::new();
        let topic = broker
            .create_in_memory_topic("flush-test", TopicOptions::BalancedOnly { capacity: 4 })
            .unwrap();
        let _sub = topic
            .subscribe(
                SubscriptionMode::Balanced {
                    group: SubscriptionGroupName::from("g"),
                },
                SubscriberOptions::default(),
            )
            .unwrap();
        topic.publish(Arc::new(42)).await.unwrap();

        let mut monitor =
            TopicMetricsMonitor::new(registry.clone(), telemetry.reporter(), vec![topic]);
        monitor
            .finish_reporting_until(Instant::now() + std::time::Duration::from_secs(2))
            .await
            .expect("finish_reporting_until should flush with running collector");

        let batch = registry.drain_metric_export_batch();
        let balanced_set = batch
            .metric_sets
            .iter()
            .find(|s| s.descriptor.name == "topic.balanced")
            .expect("flushed topic.balanced set should be present");
        let depth_idx = balanced_set
            .descriptor
            .metrics
            .iter()
            .position(|f| f.name == "queue.depth")
            .expect("queue.depth field exists");
        assert_eq!(balanced_set.values[depth_idx], MetricValue::U64(1));

        drop(monitor);
        cancel.cancel();
        let _ = collector_task.await;
    }
}
