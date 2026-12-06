// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Topic module: broker, topic state, subscription, and related types.

mod backend;
mod binding;
mod broker;
mod handle;
mod subscription;
#[allow(clippy::module_inception)] // topic/topic.rs holds the core topic-state internals.
mod topic;
mod topic_set;
mod types;

#[cfg(test)]
mod tests;

pub use backend::{InMemoryBackend, SubscriptionBackend, TopicBackend, TopicState};
pub use binding::PipelineTopicBinding;
pub use broker::TopicBroker;
pub use handle::{TopicHandle, TrackedTopicPublisher};
pub use otel_arrow_dfe_config::topic::{
    TopicAckPropagationMode, TopicBroadcastAckMode, TopicBroadcastOnLagPolicy,
    TopicQueueOnFullPolicy,
};
pub use otel_arrow_dfe_config::{SubscriptionGroupName, TopicName};
pub use subscription::{Delivery, RecvDelivery, Subscription};
pub use topic_set::TopicSet;
pub use types::{
    AckFromResult, BalancedGroupMetricsSnapshot, BroadcastRingMetricsSnapshot,
    BroadcastSubscriberId, Envelope, PublishOutcome, RecvItem, SubscriberOptions, SubscriptionMode,
    TopicMetricsSnapshot, TopicOptions, TopicPublishOutcomeConfig, TrackedPublishOutcome,
    TrackedPublishPermit, TrackedPublishReceipt, TrackedPublishTracker, TrackedTryPublishOutcome,
};
