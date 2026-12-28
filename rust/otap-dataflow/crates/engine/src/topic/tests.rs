// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Integration tests covering all subscription modes, ack/nack, backpressure,
//! multi-threaded correctness, topic lifecycle, and TopicSet.
//!
//! Tests are grouped by section headers. The test names follow the pattern
//! `<feature>_<scenario>` and are designed to be self-documenting.
//!
//! # Key Properties Verified
//!
//! - **Balanced**: exactly-once delivery within a group, per-subscriber ordering,
//!   no cross-group interference, backpressure blocking.
//! - **Broadcast**: all-receive, in-order delivery, lag reporting for slow
//!   subscribers, slow subscribers don't block fast ones.
//! - **Mode enforcement**: `BalancedOnly` rejects broadcast (and vice versa),
//!   `BalancedOnly` enforces single consumer group.
//! - **Ack/nack**: tracked publish outcomes, per-publisher independence,
//!   bounded in-flight tracking, disabled-when-not-tracked.
//! - **Lifecycle**: `remove_topic` closes the topic (publish fails, recv gets
//!   Closed), removed topics can be recreated independently, `close_all` shuts
//!   everything down.
//! - **TopicSet**: insert/get/remove semantics, overwrite returns previous,
//!   remove-does-not-close, clone-shares-state.

use crate::error::Error;
use crate::topic::backend::{InMemoryBackend, SubscriptionBackend};
use crate::topic::subscription::{DeliveryBackend, DeliveryStorageKind};
use crate::topic::topic::{BroadcastReadResult, FastBroadcastRing};
use crate::topic::types::{
    AckFromResult, BroadcastSubscriberId, Envelope, NackFromResult, PublishOutcome, RecvItem,
    SubscriberOptions, SubscriptionMode, TopicOptions, TopicPublishOutcomeConfig,
    TrackedPublishOutcome, TrackedPublishPermit, TrackedPublishTracker, TrackedTryPublishOutcome,
};
use crate::topic::{Delivery, RecvDelivery, Subscription, TopicBroker, TopicSet};
use otel_arrow_dfe_config::topic::{TopicBroadcastAckMode, TopicBroadcastOnLagPolicy};
use otel_arrow_dfe_config::{SubscriptionGroupName, TopicName};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{Barrier, Semaphore, watch};
use tokio::task::JoinSet;

// =========================================================================
// Balanced mode - single group
// =========================================================================

// Two subscribers in the same consumer group receive all 100 messages between
// them with no duplicates and no losses.
#[tokio::test]
async fn balanced_single_group_all_messages_delivered_exactly_once() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic("test", TopicOptions::default())
        .unwrap();

    let mut sub1 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut sub2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let n = 100u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut received = HashSet::new();
    let mut order1 = Vec::new();
    let mut order2 = Vec::new();

    loop {
        tokio::select! {
            r = sub1.recv() => {
                match r {
                    Ok(RecvItem::Message(env)) => {
                        assert!(received.insert(env.id), "duplicate id={}", env.id);
                        order1.push(*env.payload);
                    }
                    Err(_) => break,
                    _ => {}
                }
            }
            r = sub2.recv() => {
                match r {
                    Ok(RecvItem::Message(env)) => {
                        assert!(received.insert(env.id), "duplicate id={}", env.id);
                        order2.push(*env.payload);
                    }
                    Err(_) => break,
                    _ => {}
                }
            }
        }
    }

    // Drain remaining from both.
    while let Ok(RecvItem::Message(env)) = sub1.recv().await {
        assert!(received.insert(env.id), "duplicate id={}", env.id);
        order1.push(*env.payload);
    }
    while let Ok(RecvItem::Message(env)) = sub2.recv().await {
        assert!(received.insert(env.id), "duplicate id={}", env.id);
        order2.push(*env.payload);
    }

    // All messages delivered.
    let all_payloads: HashSet<u64> = order1.iter().chain(order2.iter()).copied().collect();
    assert_eq!(all_payloads.len(), n as usize);
    for i in 0..n {
        assert!(all_payloads.contains(&i), "missing payload {i}");
    }
}

// Each subscriber within a consumer group receives its subset of messages in
// strictly increasing ID order.
#[tokio::test]
async fn balanced_single_group_preserves_order_per_subscriber() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic("test-order", TopicOptions::default())
        .unwrap();

    let mut sub1 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut sub2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let n = 200u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut ids1 = Vec::new();
    let mut ids2 = Vec::new();

    while let Ok(RecvItem::Message(env)) = sub1.recv().await {
        ids1.push(env.id);
    }
    while let Ok(RecvItem::Message(env)) = sub2.recv().await {
        ids2.push(env.id);
    }

    // Each subscriber's stream must be in strictly increasing id order.
    for w in ids1.windows(2) {
        assert!(w[0] < w[1], "out of order in sub1: {} >= {}", w[0], w[1]);
    }
    for w in ids2.windows(2) {
        assert!(w[0] < w[1], "out of order in sub2: {} >= {}", w[0], w[1]);
    }
}

// Four subscribers in one group collectively receive all 500 messages with no
// duplicate IDs.
#[tokio::test]
async fn balanced_no_duplicates_within_group() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic("dup-test", TopicOptions::default())
        .unwrap();

    let num_subs = 4;
    let mut subs: Vec<_> = (0..num_subs)
        .map(|_| {
            topic
                .subscribe(
                    SubscriptionMode::Balanced {
                        group: SubscriptionGroupName::from("g1"),
                    },
                    SubscriberOptions::default(),
                )
                .unwrap()
        })
        .collect();

    let n = 500u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut all_ids = HashSet::new();
    for sub in subs.iter_mut() {
        while let Ok(RecvItem::Message(env)) = sub.recv().await {
            assert!(all_ids.insert(env.id), "duplicate id={}", env.id);
        }
    }
    assert_eq!(all_ids.len(), n as usize);
}

// =========================================================================
// Balanced mode - multiple groups
// =========================================================================

// Two consumer groups on the same topic each receive all messages independently,
// within each group delivery is split across subscribers with ordering preserved.
#[tokio::test]
async fn balanced_multiple_groups_independent() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic("multi-group", TopicOptions::default())
        .unwrap();

    let mut sub_g1_a = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("group-A"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut sub_g1_b = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("group-A"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut sub_g2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("group-B"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let n = 100u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    // Group A: messages split between sub_g1_a and sub_g1_b.
    let mut ga_ids = HashSet::new();
    let mut ga_a_ids = Vec::new();
    let mut ga_b_ids = Vec::new();
    while let Ok(RecvItem::Message(env)) = sub_g1_a.recv().await {
        ga_a_ids.push(env.id);
        _ = ga_ids.insert(env.id);
    }
    while let Ok(RecvItem::Message(env)) = sub_g1_b.recv().await {
        ga_b_ids.push(env.id);
        assert!(ga_ids.insert(env.id), "duplicate in group-A");
    }
    assert_eq!(ga_ids.len(), n as usize);

    // Group B: sub_g2 gets all messages.
    let mut gb_ids = HashSet::new();
    let mut gb_order = Vec::new();
    while let Ok(RecvItem::Message(env)) = sub_g2.recv().await {
        _ = gb_ids.insert(env.id);
        gb_order.push(env.id);
    }
    assert_eq!(gb_ids.len(), n as usize);

    // Group B ordering preserved.
    for w in gb_order.windows(2) {
        assert!(w[0] < w[1]);
    }

    // Both groups ordered independently.
    for w in ga_a_ids.windows(2) {
        assert!(w[0] < w[1]);
    }
    for w in ga_b_ids.windows(2) {
        assert!(w[0] < w[1]);
    }
}

// =========================================================================
// Broadcast mode
// =========================================================================

// Three broadcast subscribers each receive all 100 messages in the exact
// published order.
#[tokio::test]
async fn broadcast_all_subscribers_see_all_messages_in_order() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic(
            "broadcast-test",
            TopicOptions::Mixed {
                balanced_capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
                broadcast_capacity: 1024,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut sub1 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub2 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub3 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let n = 100u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    for sub in [&mut sub1, &mut sub2, &mut sub3] {
        let mut received = Vec::new();
        while let Ok(RecvItem::Message(env)) = sub.recv().await {
            received.push(*env.payload);
        }
        assert_eq!(received.len(), n as usize);
        for (i, &val) in received.iter().enumerate() {
            assert_eq!(val, i as u64);
        }
    }
}

// A slow broadcast subscriber with a small ring buffer (8 slots) receives a
// Lagged notification when the publisher overwrites unread slots.
#[tokio::test]
async fn broadcast_lag_reported_on_slow_subscriber() {
    let broker = TopicBroker::new();
    // Small broadcast buffer to force lag.
    let topic = broker
        .create_in_memory_topic(
            "broadcast-lag",
            TopicOptions::Mixed {
                balanced_capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
                broadcast_capacity: 8,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // Publish more messages than the buffer can hold without consuming.
    let n = 50u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut messages = Vec::new();
    let mut total_lagged = 0u64;
    loop {
        match sub.recv().await {
            Ok(RecvItem::Message(env)) => messages.push(*env.payload),
            Ok(RecvItem::Lagged { missed }) => total_lagged += missed,
            Err(_) => break,
        }
    }

    // We should have fewer messages than n because some were dropped.
    assert!(
        messages.len() < n as usize,
        "expected lag but got all {} messages",
        n
    );
    assert!(total_lagged > 0, "expected lag notification");

    // The messages we did receive should be in order.
    for w in messages.windows(2) {
        assert!(w[0] < w[1], "out of order: {} >= {}", w[0], w[1]);
    }
}

// A slow subscriber that never reads does not block the publisher or prevent a
// fast subscriber from receiving every message in real time.
#[tokio::test]
async fn broadcast_slow_subscriber_does_not_block_fast_subscriber() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic(
            "broadcast-no-block",
            TopicOptions::Mixed {
                balanced_capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
                broadcast_capacity: 4,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let _slow_sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut fast_sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // Publish enough to overflow slow_sub buffer, but fast_sub consumes immediately.
    for i in 0..20u64 {
        topic.publish(Arc::new(i)).await.unwrap();
        // Fast subscriber consumes each message right away.
        match fast_sub.recv().await {
            Ok(RecvItem::Message(env)) => assert_eq!(*env.payload, i),
            other => panic!("unexpected: {:?}", other),
        }
    }
    // If slow_sub blocked the publisher, we'd never get here.
}

// A lagging broadcast subscriber configured with disconnect receives one final
// lag notification and is then closed on the next recv call.
#[tokio::test]
async fn broadcast_disconnects_slow_subscriber_on_lag() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "broadcast-disconnect",
            TopicOptions::BroadcastOnly {
                capacity: 8,
                on_lag: TopicBroadcastOnLagPolicy::Disconnect,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    for i in 0..50u64 {
        topic.publish(Arc::new(i)).await.unwrap();
    }

    match sub.recv().await {
        Ok(RecvItem::Lagged { missed }) => assert!(missed > 0, "expected missed count > 0"),
        other => panic!("expected lag notification before disconnect, got {other:?}"),
    }
    assert!(matches!(sub.recv().await, Err(Error::SubscriptionClosed)));
}

// In Mixed mode, async publish now waits for full topic admission. Balanced
// backpressure therefore delays both publish completion and broadcast
// visibility, while `try_publish` remains the non-blocking API.
#[tokio::test]
async fn mixed_async_publish_waits_for_balanced_admission_before_broadcast() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "mixed-bcast-priority",
            TopicOptions::Mixed {
                balanced_capacity: 1,
                broadcast_capacity: 16,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut balanced = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut broadcast = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // Fill the balanced queue.
    topic.publish(Arc::new(1u64)).await.unwrap();

    // Second publish should block on balanced delivery, so broadcast should
    // not observe it until balanced admission succeeds.
    let topic_clone = topic.clone();
    let second_publish = tokio::spawn(async move {
        topic_clone.publish(Arc::new(2u64)).await.unwrap();
    });

    // First message.
    match broadcast.recv().await {
        Ok(RecvItem::Message(env)) => assert_eq!(*env.payload, 1),
        other => panic!("unexpected: {:?}", other),
    }

    // Second message should not arrive before balanced queue is drained.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                match broadcast.recv().await {
                    Ok(RecvItem::Message(env)) => break *env.payload,
                    Ok(RecvItem::Lagged { .. }) => continue,
                    Err(e) => panic!("unexpected recv error: {e:?}"),
                }
            }
        })
        .await
        .is_err(),
        "broadcast delivery should wait for balanced admission on async publish"
    );

    // Publisher task should still be blocked on balanced queue.
    assert!(
        !second_publish.is_finished(),
        "second publish should still be blocked by balanced backpressure"
    );

    // Drain balanced queue to unblock publisher and then observe the second
    // broadcast message.
    _ = balanced.recv().await.unwrap();
    second_publish.await.unwrap();

    let second = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match broadcast.recv().await {
                Ok(RecvItem::Message(env)) => break *env.payload,
                Ok(RecvItem::Lagged { .. }) => continue,
                Err(e) => panic!("unexpected recv error: {e:?}"),
            }
        }
    })
    .await
    .expect("broadcast delivery should resume after balanced admission succeeds");
    assert_eq!(second, 2);

    _ = balanced.recv().await.unwrap();
    topic.close();
}

// A blocked mixed publish must not reserve capacity on balanced groups that
// were otherwise ready to admit the message.
#[tokio::test]
async fn mixed_async_publish_does_not_reserve_free_groups_while_waiting() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "mixed-no-convoy",
            TopicOptions::Mixed {
                balanced_capacity: 1,
                broadcast_capacity: 16,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut fast = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("fast"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut slow = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("slow"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    topic.publish(Arc::new(1u64)).await.unwrap();

    match fast.recv().await.unwrap() {
        RecvItem::Message(env) => assert_eq!(*env.payload, 1),
        other => panic!("unexpected first fast item: {other:?}"),
    }

    let topic_clone = topic.clone();
    let blocked_publish = tokio::spawn(async move {
        topic_clone.publish(Arc::new(2u64)).await.unwrap();
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !blocked_publish.is_finished(),
        "publish should still be blocked by the slow group"
    );

    let mut permits = topic.debug_balanced_available_permits();
    permits.sort_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));
    assert_eq!(
        permits,
        vec![
            (SubscriptionGroupName::from("fast"), 1),
            (SubscriptionGroupName::from("slow"), 0),
        ],
        "blocked mixed publish should not hold the fast group's permit"
    );

    match slow.recv().await.unwrap() {
        RecvItem::Message(env) => assert_eq!(*env.payload, 1),
        other => panic!("unexpected first slow item: {other:?}"),
    }

    blocked_publish.await.unwrap();

    match fast.recv().await.unwrap() {
        RecvItem::Message(env) => assert_eq!(*env.payload, 2),
        other => panic!("unexpected second fast item: {other:?}"),
    }
    match slow.recv().await.unwrap() {
        RecvItem::Message(env) => assert_eq!(*env.payload, 2),
        other => panic!("unexpected second slow item: {other:?}"),
    }

    topic.close();
}

// Dropping a blocked async mixed-topic publish must not partially publish to
// broadcast subscribers before balanced admission succeeds.
#[tokio::test]
async fn mixed_async_publish_drop_does_not_publish_to_broadcast() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "mixed-cancel-no-broadcast",
            TopicOptions::Mixed {
                balanced_capacity: 1,
                broadcast_capacity: 16,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut balanced = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut broadcast = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    topic.publish(Arc::new(1u64)).await.unwrap();

    let mut publish = Box::pin(topic.publish(Arc::new(2u64)));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), publish.as_mut())
            .await
            .is_err(),
        "second publish should block while balanced capacity is full"
    );

    match broadcast.recv().await.unwrap() {
        RecvItem::Message(env) => assert_eq!(*env.payload, 1),
        other => panic!("unexpected first broadcast item: {other:?}"),
    }
    drop(publish);

    assert!(
        tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                match broadcast.recv().await {
                    Ok(RecvItem::Message(env)) => break *env.payload,
                    Ok(RecvItem::Lagged { .. }) => continue,
                    Err(e) => panic!("unexpected recv error: {e:?}"),
                }
            }
        })
        .await
        .is_err(),
        "dropping a blocked publish must not leak a broadcast delivery"
    );

    match balanced.recv().await.unwrap() {
        RecvItem::Message(env) => assert_eq!(*env.payload, 1),
        other => panic!("unexpected balanced item: {other:?}"),
    }
}

// Dropping a blocked tracked publish must release the publisher's in-flight
// slot so later non-blocking attempts fail only on topic capacity, not leaked
// tracked publisher capacity.
#[tokio::test]
async fn blocked_tracked_publish_drop_releases_in_flight_capacity() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "tracked-publish-drop",
            TopicOptions::BalancedOnly { capacity: 1 },
            InMemoryBackend,
        )
        .unwrap();

    let _balanced = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    topic.publish(Arc::new(1u64)).await.unwrap();

    let tracked = topic.tracked_publisher_with_config(TopicPublishOutcomeConfig {
        max_in_flight: 1,
        timeout: Duration::from_secs(30),
    });
    let mut blocked = Box::pin(tracked.publish(Arc::new(2u64)));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), blocked.as_mut())
            .await
            .is_err(),
        "tracked publish should block while balanced capacity is full"
    );
    drop(blocked);

    assert!(
        matches!(
            tracked.try_publish(Arc::new(3u64)).unwrap(),
            TrackedTryPublishOutcome::DroppedOnFull
        ),
        "dropping the blocked tracked publish should release the in-flight slot"
    );
}

// Broadcast delivery permits keep ownership of one message until the caller
// commits it, preventing the subscription from advancing past the permitted item.
#[tokio::test]
async fn broadcast_delivery_commit_advances_to_next_message() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "broadcast-delivery-permit",
            TopicOptions::BroadcastOnly {
                capacity: 16,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    topic.publish(Arc::new(1u64)).await.unwrap();
    topic.publish(Arc::new(2u64)).await.unwrap();

    let first = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(delivery) => delivery,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag notification"),
    };
    assert_eq!(first.message_id(), 1);
    assert_eq!(*first.envelope().payload, 1);

    assert!(
        tokio::time::timeout(Duration::from_millis(200), sub.recv_delivery())
            .await
            .is_err(),
        "second delivery should stay blocked while the first delivery permit is held"
    );

    first.commit();

    let second = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(delivery) => delivery,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag notification"),
    };
    assert_eq!(second.message_id(), 2);
    assert_eq!(*second.envelope().payload, 2);
    second.commit();
}

// Balanced deliveries from the in-memory backend use the specialized inline
// finalizer path instead of the opaque fallback.
#[tokio::test]
async fn balanced_delivery_uses_specialized_inline_storage() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "balanced-inline-delivery",
            TopicOptions::default(),
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    topic.publish(Arc::new(7u64)).await.unwrap();

    let delivery = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(delivery) => delivery,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag notification"),
    };
    assert_eq!(delivery.storage_kind(), DeliveryStorageKind::Balanced);
    delivery.commit();
}

// Broadcast deliveries from the in-memory backend use the specialized inline
// finalizer path instead of the opaque fallback.
#[tokio::test]
async fn broadcast_delivery_uses_specialized_inline_storage() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "broadcast-inline-delivery",
            TopicOptions::BroadcastOnly {
                capacity: 16,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    topic.publish(Arc::new(11u64)).await.unwrap();

    let delivery = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(delivery) => delivery,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag notification"),
    };
    assert_eq!(delivery.storage_kind(), DeliveryStorageKind::Broadcast);
    delivery.commit();
}

// Custom backends still work through the opaque delivery fallback even though
// the in-memory backend now uses specialized inline storage.
#[tokio::test]
async fn opaque_delivery_fallback_still_works() {
    struct OpaqueDelivery {
        envelope: Envelope<u64>,
        aborted: Arc<AtomicBool>,
    }

    impl DeliveryBackend<u64> for OpaqueDelivery {
        fn envelope(&self) -> &Envelope<u64> {
            &self.envelope
        }

        fn commit(&mut self) {}

        fn abort(&mut self, _reason: Arc<str>) -> Result<(), Error> {
            self.aborted.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn abandon(&mut self) {}
    }

    struct OpaqueSubscription {
        yielded: bool,
        aborted: Arc<AtomicBool>,
    }

    impl SubscriptionBackend<u64> for OpaqueSubscription {
        fn poll_recv_delivery(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<RecvDelivery<u64>, Error>> {
            if self.yielded {
                Poll::Ready(Err(Error::SubscriptionClosed))
            } else {
                self.yielded = true;
                Poll::Ready(Ok(RecvDelivery::Message(Delivery::new_opaque(Box::new(
                    OpaqueDelivery {
                        envelope: Envelope {
                            id: 41,
                            payload: Arc::new(99u64),
                            tracked: false,
                        },
                        aborted: Arc::clone(&self.aborted),
                    },
                )))))
            }
        }

        fn ack(&self, _id: u64) -> Result<(), Error> {
            Ok(())
        }

        fn nack(&self, _id: u64, _reason: Arc<str>) -> Result<(), Error> {
            Ok(())
        }
    }

    let aborted = Arc::new(AtomicBool::new(false));
    let mut subscription = Subscription::new(Box::new(OpaqueSubscription {
        yielded: false,
        aborted: Arc::clone(&aborted),
    }));

    let delivery = match subscription.recv_delivery().await.unwrap() {
        RecvDelivery::Message(delivery) => delivery,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag notification"),
    };
    assert_eq!(delivery.storage_kind(), DeliveryStorageKind::Opaque);
    delivery.abort("opaque fallback abort").unwrap();
    assert!(aborted.load(Ordering::SeqCst));
}

// Aborting an unforwarded tracked delivery must resolve its tracked publish as
// a Nack owned by the delivery object itself.
#[tokio::test]
async fn tracked_delivery_abort_resolves_publish_outcome() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "tracked-delivery-abort",
            TopicOptions::default(),
            InMemoryBackend,
        )
        .unwrap();

    let tracked = topic.tracked_publisher();
    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let receipt = tracked.publish(Arc::new(42u64)).await.unwrap();
    let delivery = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(delivery) => delivery,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag notification"),
    };

    delivery
        .abort("downstream rejected before forward")
        .unwrap();
    assert_eq!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack {
            reason: Arc::from("downstream rejected before forward"),
        }
    );
}

// In Mixed mode, a lagging broadcast subscriber can be disconnected without
// affecting fast broadcast subscribers or balanced delivery.
#[tokio::test]
async fn mixed_disconnects_only_lagging_broadcast_subscriber() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_in_memory_topic(
            "mixed-broadcast-disconnect",
            TopicOptions::Mixed {
                balanced_capacity: 32,
                broadcast_capacity: 4,
                on_lag: TopicBroadcastOnLagPolicy::Disconnect,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut balanced = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("workers"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut slow_broadcast = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut fast_broadcast = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    for i in 0..20u64 {
        topic.publish(Arc::new(i)).await.unwrap();
        match fast_broadcast.recv().await {
            Ok(RecvItem::Message(env)) => assert_eq!(*env.payload, i),
            other => panic!("fast broadcast subscriber should stay current: {other:?}"),
        }
    }

    match slow_broadcast.recv().await {
        Ok(RecvItem::Lagged { missed }) => assert!(missed > 0, "expected lagged slow subscriber"),
        other => panic!("expected lag notification for slow broadcast subscriber, got {other:?}"),
    }
    assert!(matches!(
        slow_broadcast.recv().await,
        Err(Error::SubscriptionClosed)
    ));

    match balanced.recv().await {
        Ok(RecvItem::Message(env)) => assert_eq!(*env.payload, 0),
        other => panic!("balanced subscriber should still receive messages: {other:?}"),
    }
}

// =========================================================================
// Subscriber choice - publisher API identical
// =========================================================================

// A single publish call delivers the message to both a balanced and a broadcast
// subscriber, proving the publisher API is mode-agnostic.
#[tokio::test]
async fn publisher_api_identical_for_all_subscriber_modes() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic("choice-test", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    // Mix of balanced and broadcast subscribers.
    let mut balanced = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut broadcast = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // Publisher doesn't know or care about subscriber modes.
    topic.publish(Arc::new("hello".to_string())).await.unwrap();
    topic.close();

    // Both receive the message.
    match balanced.recv().await {
        Ok(RecvItem::Message(env)) => assert_eq!(*env.payload, "hello"),
        other => panic!("unexpected: {:?}", other),
    }
    match broadcast.recv().await {
        Ok(RecvItem::Message(env)) => assert_eq!(*env.payload, "hello"),
        other => panic!("unexpected: {:?}", other),
    }
}

// =========================================================================
// Ack/Nack
// =========================================================================

// Tracked publishes resolve to the ack/nack reported by downstream subscribers.
#[tokio::test]
async fn tracked_publish_outcomes_received_when_enabled() {
    let broker = TopicBroker::new();
    let base = broker
        .create_topic("ack-test", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let topic = base.tracked_publisher();

    let mut sub = base
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let receipt1 = topic.publish(Arc::new(42u64)).await.unwrap();
    let receipt2 = topic.publish(Arc::new(43u64)).await.unwrap();

    let env1 = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };
    let env2 = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };

    sub.ack(env1.id).unwrap();
    sub.nack(env2.id, "bad data").unwrap();

    assert_eq!(
        receipt1.wait_for_outcome().await,
        TrackedPublishOutcome::Ack
    );
    assert_eq!(
        receipt2.wait_for_outcome().await,
        TrackedPublishOutcome::Nack {
            reason: Arc::from("bad data"),
        }
    );
}

// Publishing without the tracked publisher means ack/nack returns MessageNotTracked.
#[tokio::test]
async fn ack_nack_fail_when_message_is_not_tracked() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic("no-ack", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    topic.publish(Arc::new(1)).await.unwrap();

    let env = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };

    match sub.ack(env.id) {
        Err(Error::MessageNotTracked) => {}
        other => panic!("expected MessageNotTracked, got {:?}", other),
    }
}

// Tracked publishers expose a bounded in-flight limit on try_publish.
#[tokio::test]
async fn tracked_try_publish_respects_max_in_flight() {
    let broker = TopicBroker::new();
    let base = broker
        .create_topic("ack-full", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let topic = base.tracked_publisher_with_config(TopicPublishOutcomeConfig {
        max_in_flight: 1,
        timeout: Duration::from_secs(30),
    });

    let mut sub = base
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let receipt = topic.publish(Arc::new(1u64)).await.unwrap();
    assert!(matches!(
        topic.try_publish(Arc::new(2u64)).unwrap(),
        TrackedTryPublishOutcome::MaxInFlightReached
    ));

    let env = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };
    sub.ack(env.id).unwrap();

    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

// =========================================================================
// Backpressure
// =========================================================================

// A balanced topic with capacity=2 blocks the third publish until the
// subscriber drains a message, verifying backpressure.
#[tokio::test]
async fn balanced_backpressure_blocks_publisher() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "backpressure",
            TopicOptions::Mixed {
                balanced_capacity: 2,
                broadcast_capacity: TopicOptions::DEFAULT_BROADCAST_CAPACITY,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    // Fill the buffer.
    topic.publish(Arc::new(1)).await.unwrap();
    topic.publish(Arc::new(2)).await.unwrap();

    // Next publish should block because buffer is full.
    let topic_clone = topic.clone();
    let handle = tokio::spawn(async move {
        topic_clone.publish(Arc::new(3)).await.unwrap();
    });

    // Give the publisher task a moment to block.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!handle.is_finished(), "publish should be blocked");

    // Consume one message to unblock.
    let _ = sub.recv().await.unwrap();

    // Now the publisher should complete.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(handle.is_finished(), "publish should have completed");
}

// =========================================================================
// Multi-threaded correctness
// =========================================================================

// Four concurrent publisher tasks send 250 messages each; two subscribers in
// the same group collect all 1000 with no duplicates across real OS threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn balanced_multi_threaded_no_duplicates() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic("mt-balanced", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let num_publishers = 4;
    let msgs_per_publisher = 250;
    let total = num_publishers * msgs_per_publisher;

    // Create subscribers BEFORE publishers so the consumer group exists.
    let mut sub1 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut sub2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    // Spawn publishers on different tasks (potentially different threads).
    let mut pub_handles = Vec::new();
    for p in 0..num_publishers {
        let t = topic.clone();
        pub_handles.push(tokio::spawn(async move {
            for i in 0..msgs_per_publisher {
                let val = (p * msgs_per_publisher + i) as u64;
                t.publish(Arc::new(val)).await.unwrap();
            }
        }));
    }

    // Wait for publishers.
    for h in pub_handles {
        h.await.unwrap();
    }
    topic.close();

    let mut all_ids = HashSet::new();
    while let Ok(RecvItem::Message(env)) = sub1.recv().await {
        assert!(all_ids.insert(env.id));
    }
    while let Ok(RecvItem::Message(env)) = sub2.recv().await {
        assert!(all_ids.insert(env.id));
    }
    assert_eq!(all_ids.len(), total);
}

// A publisher task and two subscriber tasks run on separate OS threads; both
// subscribers receive all 500 messages in order with a large enough ring buffer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broadcast_multi_threaded_all_receive() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "mt-broadcast",
            TopicOptions::Mixed {
                balanced_capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
                broadcast_capacity: 2048,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let n = 500u64;

    let mut sub1 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub2 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let t = topic.clone();
    let pub_handle = tokio::spawn(async move {
        for i in 0..n {
            t.publish(Arc::new(i)).await.unwrap();
        }
        t.close();
    });

    let h1 = tokio::spawn(async move {
        let mut received = Vec::new();
        loop {
            match sub1.recv().await {
                Ok(RecvItem::Message(env)) => received.push(*env.payload),
                Ok(RecvItem::Lagged { .. }) => {}
                Err(_) => break,
            }
        }
        received
    });

    let h2 = tokio::spawn(async move {
        let mut received = Vec::new();
        loop {
            match sub2.recv().await {
                Ok(RecvItem::Message(env)) => received.push(*env.payload),
                Ok(RecvItem::Lagged { .. }) => {}
                Err(_) => break,
            }
        }
        received
    });

    pub_handle.await.unwrap();
    let r1 = h1.await.unwrap();
    let r2 = h2.await.unwrap();

    // Both should receive all messages (buffer large enough).
    assert_eq!(r1.len(), n as usize);
    assert_eq!(r2.len(), n as usize);

    // In order.
    for w in r1.windows(2) {
        assert!(w[0] < w[1]);
    }
    for w in r2.windows(2) {
        assert!(w[0] < w[1]);
    }
}

// =========================================================================
// Edge: no subscribers
// =========================================================================

// Publishing to a topic with zero subscribers succeeds silently (messages are
// dropped rather than causing an error).
#[tokio::test]
async fn publish_with_no_subscribers_succeeds() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic("empty", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    // Publishing to a topic with no subscribers should succeed (messages are dropped).
    topic.publish(Arc::new(42)).await.unwrap();
}

// =========================================================================
// Edge: subscriber receives only after subscribe
// =========================================================================

// Messages published before a subscriber joins are not delivered; only messages
// published after subscribe are received.
#[tokio::test]
async fn subscriber_only_receives_messages_after_subscribe() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic("late-sub", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    // Publish before subscribing.
    topic.publish(Arc::new(1)).await.unwrap();
    topic.publish(Arc::new(2)).await.unwrap();

    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    // Publish after subscribing.
    topic.publish(Arc::new(3)).await.unwrap();
    topic.close();

    let mut received = Vec::new();
    while let Ok(RecvItem::Message(env)) = sub.recv().await {
        received.push(*env.payload);
    }
    // Should only have message 3 (published after subscribe).
    assert_eq!(received, vec![3]);
}

// =========================================================================
// BalancedOnly mode
// =========================================================================

// A BalancedOnly topic delivers 50 messages in order to a single subscriber.
#[tokio::test]
async fn balanced_only_basic_delivery() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bo-basic",
            TopicOptions::BalancedOnly {
                capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let n = 50u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut received = Vec::new();
    while let Ok(RecvItem::Message(env)) = sub.recv().await {
        received.push(*env.payload);
    }
    assert_eq!(received.len(), n as usize);
    for (i, &val) in received.iter().enumerate() {
        assert_eq!(val, i as u64);
    }
}

// A BalancedOnly topic returns BroadcastNotSupported when a broadcast
// subscription is attempted.
#[tokio::test]
async fn balanced_only_rejects_broadcast() {
    let broker: TopicBroker<u64> = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bo-no-bcast",
            TopicOptions::BalancedOnly {
                capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
            },
            InMemoryBackend,
        )
        .unwrap();

    match topic.subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default()) {
        Err(Error::SubscribeBroadcastNotSupported) => {}
        Ok(_) => panic!("expected BroadcastNotSupported, got Ok"),
        Err(e) => panic!("expected BroadcastNotSupported, got Err({e:?})"),
    }
}

// A BalancedOnly topic allows multiple subscribers in the same group but
// returns SingleGroupViolation for a second group name.
#[tokio::test]
async fn balanced_only_rejects_second_group() {
    let broker: TopicBroker<u64> = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bo-single-group",
            TopicOptions::BalancedOnly {
                capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
            },
            InMemoryBackend,
        )
        .unwrap();

    // First group succeeds.
    let _sub1 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    // Same group succeeds (adds another subscriber).
    let _sub2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    // Different group fails.
    match topic.subscribe(
        SubscriptionMode::Balanced {
            group: SubscriptionGroupName::from("g2"),
        },
        SubscriberOptions::default(),
    ) {
        Err(Error::SubscribeSingleGroupViolation) => {}
        Ok(_) => panic!("expected SingleGroupViolation, got Ok"),
        Err(e) => panic!("expected SingleGroupViolation, got Err({e:?})"),
    }
}

// A closed BalancedOnly topic rejects new balanced subscriptions.
#[tokio::test]
async fn balanced_only_rejects_balanced_subscribe_after_close() {
    let broker: TopicBroker<u64> = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bo-closed-subscribe",
            TopicOptions::BalancedOnly {
                capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
            },
            InMemoryBackend,
        )
        .unwrap();
    topic.close();

    match topic.subscribe(
        SubscriptionMode::Balanced {
            group: SubscriptionGroupName::from("g1"),
        },
        SubscriberOptions::default(),
    ) {
        Err(Error::TopicClosed) => {}
        Ok(_) => panic!("expected TopicClosed, got Ok"),
        Err(e) => panic!("expected TopicClosed, got Err({e:?})"),
    }
}

// A closed Mixed topic rejects new balanced subscriptions.
#[tokio::test]
async fn mixed_rejects_balanced_subscribe_after_close() {
    let broker: TopicBroker<u64> = TopicBroker::new();
    let topic = broker
        .create_topic(
            "mixed-closed-subscribe",
            TopicOptions::Mixed {
                balanced_capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
                broadcast_capacity: TopicOptions::DEFAULT_BROADCAST_CAPACITY,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();
    topic.close();

    match topic.subscribe(
        SubscriptionMode::Balanced {
            group: SubscriptionGroupName::from("g1"),
        },
        SubscriberOptions::default(),
    ) {
        Err(Error::TopicClosed) => {}
        Ok(_) => panic!("expected TopicClosed, got Ok"),
        Err(e) => panic!("expected TopicClosed, got Err({e:?})"),
    }
}

// Two subscribers in a BalancedOnly topic's single group collectively receive
// all 200 messages with no duplicates.
#[tokio::test]
async fn balanced_only_no_messages_lost() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bo-no-loss",
            TopicOptions::BalancedOnly {
                capacity: TopicOptions::DEFAULT_BALANCED_CAPACITY,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub1 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut sub2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let n = 200u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut all_ids = HashSet::new();
    while let Ok(RecvItem::Message(env)) = sub1.recv().await {
        assert!(all_ids.insert(env.id), "duplicate id={}", env.id);
    }
    while let Ok(RecvItem::Message(env)) = sub2.recv().await {
        assert!(all_ids.insert(env.id), "duplicate id={}", env.id);
    }
    assert_eq!(all_ids.len(), n as usize);
}

// =========================================================================
// BroadcastOnly mode
// =========================================================================

// A BroadcastOnly topic delivers all 50 messages in order to each of two
// subscribers.
#[tokio::test]
async fn broadcast_only_basic_delivery() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bro-basic",
            TopicOptions::BroadcastOnly {
                capacity: 1024,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub1 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub2 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let n = 50u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    for sub in [&mut sub1, &mut sub2] {
        let mut received = Vec::new();
        while let Ok(RecvItem::Message(env)) = sub.recv().await {
            received.push(*env.payload);
        }
        assert_eq!(received.len(), n as usize);
        for (i, &val) in received.iter().enumerate() {
            assert_eq!(val, i as u64);
        }
    }
}

// A BroadcastOnly topic returns BalancedNotSupported when a balanced
// subscription is attempted.
#[tokio::test]
async fn broadcast_only_rejects_balanced() {
    let broker: TopicBroker<u64> = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bro-no-balanced",
            TopicOptions::BroadcastOnly {
                capacity: TopicOptions::DEFAULT_BROADCAST_CAPACITY,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    match topic.subscribe(
        SubscriptionMode::Balanced {
            group: SubscriptionGroupName::from("g1"),
        },
        SubscriberOptions::default(),
    ) {
        Err(Error::SubscribeBalancedNotSupported) => {}
        Ok(_) => panic!("expected BalancedNotSupported, got Ok"),
        Err(e) => panic!("expected BalancedNotSupported, got Err({e:?})"),
    }
}

// A BroadcastOnly topic with a small ring buffer (8 slots) reports lag when
// the publisher overwrites unread slots.
#[tokio::test]
async fn broadcast_only_lag_reported() {
    let broker = TopicBroker::new();
    let topic = broker
        .create_topic(
            "bro-lag",
            TopicOptions::BroadcastOnly {
                capacity: 8,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let n = 50u64;
    for i in 0..n {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    topic.close();

    let mut messages = Vec::new();
    let mut total_lagged = 0u64;
    loop {
        match sub.recv().await {
            Ok(RecvItem::Message(env)) => messages.push(*env.payload),
            Ok(RecvItem::Lagged { missed }) => total_lagged += missed,
            Err(_) => break,
        }
    }

    assert!(
        messages.len() < n as usize,
        "expected lag but got all {} messages",
        n
    );
    assert!(total_lagged > 0, "expected lag notification");

    for w in messages.windows(2) {
        assert!(w[0] < w[1], "out of order: {} >= {}", w[0], w[1]);
    }
}

// =========================================================================
// Per-publisher ack routing
// =========================================================================

// Two tracked publishers can publish independently and receive separate outcomes.
#[tokio::test]
async fn tracked_publishers_resolve_independently() {
    let broker = TopicBroker::new();
    let base = broker
        .create_topic("per-pub-ack", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let handle_a = base.tracked_publisher();
    let handle_b = base.tracked_publisher();

    let mut sub = base
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let receipt_a = handle_a.publish(Arc::new(100u64)).await.unwrap();
    let receipt_b = handle_b.publish(Arc::new(200u64)).await.unwrap();

    let env1 = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };
    let env2 = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };

    // Ack both.
    sub.ack(env1.id).unwrap();
    sub.ack(env2.id).unwrap();

    assert_eq!(
        receipt_a.wait_for_outcome().await,
        TrackedPublishOutcome::Ack
    );
    assert_eq!(
        receipt_b.wait_for_outcome().await,
        TrackedPublishOutcome::Ack
    );
}

// Broadcast subscribers can acknowledge tracked publishes too.
#[tokio::test]
async fn tracked_publish_broadcast_mode() {
    let broker = TopicBroker::new();
    let base = broker
        .create_topic(
            "per-pub-bcast",
            TopicOptions::BroadcastOnly {
                capacity: 1024,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let handle = base.tracked_publisher();

    let mut sub = base
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(42u64)).await.unwrap();

    let env = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };

    sub.ack(env.id).unwrap();

    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

// =========================================================================
// Broadcast `all` (consensus) ack mode - engine behavior
//
// These exercise the broadcast-only engine end to end by constructing
// `TopicOptions::BroadcastOnly { ack_mode: All, .. }` directly.
// =========================================================================

// Build an `all`-mode broadcast-only topic with the given ring capacity and
// on-lag policy.
fn all_mode_topic(
    broker: &TopicBroker<u64>,
    name: &'static str,
    capacity: usize,
    on_lag: TopicBroadcastOnLagPolicy,
) -> crate::topic::TopicHandle<u64> {
    broker
        .create_topic(
            name,
            TopicOptions::BroadcastOnly {
                capacity,
                on_lag,
                ack_mode: TopicBroadcastAckMode::All,
            },
            InMemoryBackend,
        )
        .unwrap()
}

fn recv_message_id(item: Result<RecvItem<u64>, Error>) -> u64 {
    match item.unwrap() {
        RecvItem::Message(env) => env.id,
        RecvItem::Lagged { missed } => panic!("unexpected lag of {missed} messages"),
    }
}

/// Scenario: Two eligible broadcast subscribers receive one `all`-mode tracked message.
/// Guarantees: The upstream receipt resolves only after both subscribers acknowledge it.
#[tokio::test]
async fn broadcast_all_mode_acks_only_after_all_subscribers_ack() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-ack",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub1 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub2 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    let id1 = recv_message_id(sub1.recv().await);
    let id2 = recv_message_id(sub2.recv().await);
    assert_eq!(id1, id2);

    let outcome = tokio::spawn(receipt.wait_for_outcome());

    // First subscriber acks: consensus is not yet complete.
    sub1.ack(id1).unwrap();
    tokio::task::yield_now().await;
    assert!(
        !outcome.is_finished(),
        "upstream resolved before all subscribers acked"
    );

    // Second subscriber acks: consensus completes as Ack.
    sub2.ack(id2).unwrap();
    assert_eq!(outcome.await.unwrap(), TrackedPublishOutcome::Ack);
}

/// Scenario: One required subscriber Acks and another Nacks an `all`-mode message.
/// Guarantees: Any required subscriber's Nack resolves the upstream receipt as Nack.
#[tokio::test]
async fn broadcast_all_mode_single_nack_resolves_nack() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-ack",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub1 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub2 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    let id1 = recv_message_id(sub1.recv().await);
    let id2 = recv_message_id(sub2.recv().await);

    sub1.ack(id1).unwrap();
    sub2.nack(id2, Arc::from("downstream rejected")).unwrap();

    match receipt.wait_for_outcome().await {
        TrackedPublishOutcome::Nack { reason } => assert_eq!(&*reason, "downstream rejected"),
        other => panic!("expected Nack, got {other:?}"),
    }
}

/// Scenario: A required subscriber lag-disconnects before acknowledging a tracked message.
/// Guarantees: The outstanding upstream receipt resolves as Nack.
#[tokio::test]
async fn broadcast_all_mode_lag_disconnect_before_ack_nacks() {
    let broker = TopicBroker::<u64>::new();
    // Tiny ring so untracked publishes overwrite the tracked message's slot.
    let topic = all_mode_topic(&broker, "all-lag", 4, TopicBroadcastOnLagPolicy::Disconnect);
    let handle = topic.tracked_publisher();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // Tracked message that requires `sub`, which never reads it.
    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    // Overwhelm the capacity-4 ring so `sub` lags past the tracked message.
    for i in 0..8u64 {
        topic.publish(Arc::new(i)).await.unwrap();
    }

    // The first delivery `sub` observes is a lag notification, which triggers
    // the disconnect that nacks the outstanding tracked message.
    match sub.recv().await.unwrap() {
        RecvItem::Lagged { .. } => {}
        RecvItem::Message(env) => panic!("expected lag, got message {}", env.id),
    }

    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
}

/// Scenario: A required `DropOldest` subscriber lags past an `all`-mode tracked message.
/// Guarantees: The unread message resolves promptly as Nack instead of timing out.
#[tokio::test]
async fn broadcast_all_mode_lag_drop_oldest_before_ack_nacks() {
    let broker = TopicBroker::<u64>::new();
    // Tiny ring so untracked publishes overwrite the tracked message's slot.
    let topic = all_mode_topic(
        &broker,
        "all-lag-drop",
        4,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // Tracked message that requires `sub`, which never reads it.
    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    // Overwhelm the capacity-4 ring so `sub` lags past the tracked message.
    for i in 0..8u64 {
        topic.publish(Arc::new(i)).await.unwrap();
    }

    // The first delivery `sub` observes is a lag notification. Under DropOldest
    // the subscriber stays connected, but the dropped tracked message it owed an
    // ack for must still be nacked.
    match sub.recv().await.unwrap() {
        RecvItem::Lagged { .. } => {}
        RecvItem::Message(env) => panic!("expected lag, got message {}", env.id),
    }

    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
}

/// Scenario: A required subscriber is dropped before acknowledging a tracked message.
/// Guarantees: Dropping the subscriber resolves its outstanding message as Nack.
#[tokio::test]
async fn broadcast_all_mode_drop_before_ack_nacks() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-drop",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();
    let _id = recv_message_id(sub.recv().await);

    // Drop the subscriber before acking: its outstanding message is nacked.
    drop(sub);

    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
}

/// Scenario: An `all`-mode tracked message is published with no eligible subscribers.
/// Guarantees: The upstream receipt resolves immediately as Nack instead of reporting delivery.
#[tokio::test]
async fn broadcast_all_mode_zero_subscribers_nacks_immediately() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-empty",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { reason }
            if reason.as_ref() == "broadcast publish had no eligible subscribers"
    ));
}

/// Scenario: A subscriber joins after an `all`-mode tracked message is published.
/// Guarantees: The late subscriber is excluded from that message's Ack consensus.
#[tokio::test]
async fn broadcast_all_mode_late_subscriber_not_required() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-late",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut early = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    // Late subscriber joins after the publish; it is not part of the snapshot.
    let _late = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let id = recv_message_id(early.recv().await);
    early.ack(id).unwrap();

    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

/// Scenario: A subscriber Acks one of two messages and disappears before Acking the other.
/// Guarantees: Only the still-outstanding message resolves as Nack.
#[tokio::test]
async fn broadcast_all_mode_multi_message_nacks_only_unacked() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-multi",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt1 = handle.publish(Arc::new(1)).await.unwrap();
    let receipt2 = handle.publish(Arc::new(2)).await.unwrap();

    // Ack the first message (sole required subscriber) -> Ack.
    let id1 = recv_message_id(sub.recv().await);
    sub.ack(id1).unwrap();
    assert_eq!(
        receipt1.wait_for_outcome().await,
        TrackedPublishOutcome::Ack
    );

    // Receive but do not ack the second, then drop -> only the second nacks.
    let _id2 = recv_message_id(sub.recv().await);
    drop(sub);
    assert!(matches!(
        receipt2.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
}

/// Scenario: A subscriber completes consensus and then disconnects.
/// Guarantees: The completed Ack remains terminal and the later disconnect is a no-op.
#[tokio::test]
async fn broadcast_all_mode_ack_then_disconnect_keeps_ack() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-ack-then-drop",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();
    let id = recv_message_id(sub.recv().await);
    sub.ack(id).unwrap();

    // Drop after the consensus already resolved as Ack: disconnect is a no-op.
    drop(sub);

    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

/// Scenario: A required subscriber disconnects before another subscriber's late Ack.
/// Guarantees: The Nack remains terminal and the late Ack is reported as not tracked.
#[tokio::test]
async fn broadcast_all_mode_disconnect_then_ack_keeps_nack() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-drop-then-ack",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut held = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut dropped = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    let held_id = recv_message_id(held.recv().await);
    let _dropped_id = recv_message_id(dropped.recv().await);

    // The second required subscriber disappears before acking -> Nack.
    drop(dropped);

    // The surviving subscriber's late ack is rejected: the message is resolved.
    assert!(matches!(held.ack(held_id), Err(Error::MessageNotTracked)));

    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
}

/// Scenario: A subscriber Acks and then sends a late Nack for the same message.
/// Guarantees: The late Nack cannot retract its Ack or prevent consensus completion.
#[tokio::test]
async fn broadcast_all_mode_ack_then_nack_is_ignored() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-ack-then-nack",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub1 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut sub2 = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();

    let id1 = recv_message_id(sub1.recv().await);
    let id2 = recv_message_id(sub2.recv().await);

    // sub1 acks (leaving the pending set), then nacks the same message. The Nack
    // must not override the already-counted ack.
    sub1.ack(id1).unwrap();
    sub1.nack(id1, Arc::from("late retraction")).unwrap();

    // sub2 completes the consensus -> Ack despite sub1's stray Nack.
    sub2.ack(id2).unwrap();

    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

/// Scenario: A topic closes while an `all`-mode tracked message is outstanding.
/// Guarantees: The receipt resolves as TopicClosed rather than subscriber Nack.
#[tokio::test]
async fn broadcast_all_mode_topic_close_resolves_topic_closed() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-close",
        1024,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let receipt = handle.publish(Arc::new(1)).await.unwrap();
    let _id = recv_message_id(sub.recv().await);

    topic.close();

    assert_eq!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::TopicClosed
    );
}

/// Receives and acks every message until `stop` is signalled, so the
/// subscriber never owes an unserviced `all`-mode consensus ack. Returns the
/// number of messages acked.
async fn ack_until_stopped(mut sub: Subscription<u64>, mut stop: watch::Receiver<bool>) -> u64 {
    let mut acked = 0;
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return acked,
            item = sub.recv() => match item {
                Ok(RecvItem::Message(env)) => {
                    sub.ack(env.id).expect("received message must still be tracked");
                    acked += 1;
                }
                Ok(RecvItem::Lagged { missed }) => panic!("unexpected lag of {missed} messages"),
                Err(err) => panic!("unexpected recv error: {err:?}"),
            },
        }
    }
}

/// Scenario: In `all` mode, each tracked publish races with a new subscriber
/// joining in the same round, while three long-lived subscribers and every
/// joined subscriber keep receiving and acking until all receipts resolve.
/// Guarantees: Registry and tracker contention does not deadlock; every
/// receipt resolves as Ack within a bounded wait; and each subscriber acks
/// exactly the messages published after it joined (the racing message may
/// fall on either side).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broadcast_all_mode_concurrent_publish_subscribe_resolves() {
    let broker = TopicBroker::<u64>::new();
    let topic = all_mode_topic(
        &broker,
        "all-concurrent",
        4096,
        TopicBroadcastOnLagPolicy::DropOldest,
    );
    let handle = topic.tracked_publisher();

    const MESSAGES: u64 = 64;

    // Created before any subscriber task so none can miss the stop signal.
    let (stop_tx, stop_rx) = watch::channel(false);

    // Publisher and joiner meet before every round, then subscribe and publish
    // concurrently. Joiner `i` therefore races message `i` but is registered
    // before message `i + 1` and after message `i - 1`.
    let round = Arc::new(Barrier::new(2));

    // Multi-threaded tasks are needed to contend on the registry and tracker
    // locks. Dropping a `JoinSet` aborts its tasks, so a failed assertion below
    // still cleans up every spawned task.
    let mut ackers = JoinSet::new();
    for _ in 0..3 {
        let sub = topic
            .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
            .unwrap();
        let _ = ackers.spawn(ack_until_stopped(sub, stop_rx.clone()));
    }

    let topic_for_joins = topic.clone();
    let round_for_joins = Arc::clone(&round);
    let mut joiner = JoinSet::new();
    let _ = joiner.spawn(async move {
        let mut joined = JoinSet::new();
        for i in 0..MESSAGES {
            let _ = round_for_joins.wait().await;
            let sub = topic_for_joins
                .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
                .unwrap();
            let stop = stop_rx.clone();
            let _ = joined.spawn(async move { (i, ack_until_stopped(sub, stop).await) });
        }
        joined
    });

    // Every publish and receipt must complete; the timeout only bounds a
    // failure (including a joiner that never reaches the barrier).
    let outcomes = tokio::time::timeout(Duration::from_secs(5), async {
        let mut receipts = Vec::new();
        for i in 0..MESSAGES {
            let _ = round.wait().await;
            receipts.push(handle.publish(Arc::new(i)).await.unwrap());
        }
        let mut outcomes = Vec::new();
        for receipt in receipts {
            outcomes.push(receipt.wait_for_outcome().await);
        }
        outcomes
    })
    .await
    .expect("publishes and receipts did not complete before timeout");

    // Every subscriber stays alive and acks, so no receipt may Nack.
    for outcome in &outcomes {
        assert_eq!(outcome, &TrackedPublishOutcome::Ack);
    }

    let mut joined = joiner
        .join_next()
        .await
        .expect("joiner task was spawned")
        .expect("joiner task failed");
    stop_tx
        .send(true)
        .expect("subscriber tasks hold stop receivers");

    while let Some(result) = ackers.join_next().await {
        assert_eq!(result.expect("acker task failed"), MESSAGES);
    }
    let mut joined_count = 0;
    while let Some(result) = joined.join_next().await {
        let (i, acked) = result.expect("joined subscriber task failed");
        assert!(
            (MESSAGES - 1 - i..=MESSAGES - i).contains(&acked),
            "joiner {i} acked {acked} messages"
        );
        joined_count += 1;
    }
    assert_eq!(joined_count, MESSAGES);
}

// =========================================================================
// Non-blocking publish
// =========================================================================

// try_publish reports DroppedOnFull for balanced queues without awaiting.
#[tokio::test]
async fn try_publish_balanced_only_reports_drop_on_full() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "nb-balanced",
            TopicOptions::BalancedOnly { capacity: 1 },
            InMemoryBackend,
        )
        .unwrap();

    let _sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    assert_eq!(
        topic.try_publish(Arc::new(1)).unwrap(),
        PublishOutcome::Published
    );
    assert_eq!(
        topic.try_publish(Arc::new(2)).unwrap(),
        PublishOutcome::DroppedOnFull
    );
}

// On mixed topics, try_publish is all-or-nothing across balanced and
// broadcast delivery. A balanced drop-on-full result must not leak a message
// to broadcast subscribers.
#[tokio::test]
async fn try_publish_mixed_rejects_broadcast_when_balanced_is_full() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_topic(
            "nb-mixed",
            TopicOptions::Mixed {
                balanced_capacity: 1,
                broadcast_capacity: 8,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
            InMemoryBackend,
        )
        .unwrap();

    let _balanced_sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let mut broadcast_sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    assert_eq!(
        topic.try_publish(Arc::new(10)).unwrap(),
        PublishOutcome::Published
    );
    assert_eq!(
        topic.try_publish(Arc::new(20)).unwrap(),
        PublishOutcome::DroppedOnFull
    );

    topic.close();

    let mut received = Vec::new();
    while let Ok(item) = broadcast_sub.recv().await {
        if let RecvItem::Message(env) = item {
            received.push(*env.payload);
        }
    }
    assert_eq!(received, vec![10]);
}

// =========================================================================
// Broker lifecycle methods
// =========================================================================

// get_topic returns a handle to a previously created topic by name.
#[tokio::test]
async fn get_topic_returns_existing() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("my-topic", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    let retrieved = broker.get_topic("my-topic");
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().name().as_ref(), handle.name().as_ref());
}

// get_topic returns None for a name that was never created.
#[tokio::test]
async fn get_topic_returns_none_for_missing() {
    let broker = TopicBroker::<u64>::new();
    assert!(broker.get_topic("nonexistent").is_none());
}

// get_topic_required returns UnknownTopic when missing.
#[tokio::test]
async fn get_topic_required_returns_error_for_missing() {
    let broker = TopicBroker::<u64>::new();
    let missing = "missing";
    match broker.get_topic_required(missing) {
        Err(Error::UnknownTopic { topic }) => assert_eq!(topic, missing),
        _ => panic!("expected UnknownTopic"),
    }
}

// has_topic returns false before creation and true after.
#[tokio::test]
async fn has_topic_reflects_state() {
    let broker = TopicBroker::<u64>::new();
    assert!(!broker.has_topic("t1"));
    _ = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    assert!(broker.has_topic("t1"));
}

// create_topics declares multiple topics in one call.
#[tokio::test]
async fn create_topics_batch_success() {
    let broker = TopicBroker::<u64>::new();
    let declarations = vec![
        (TopicName::parse("t-a").unwrap(), TopicOptions::default()),
        (TopicName::parse("t-b").unwrap(), TopicOptions::default()),
    ];
    let handles = broker.create_topics(declarations, InMemoryBackend).unwrap();
    assert_eq!(handles.len(), 2);
    assert!(broker.has_topic("t-a"));
    assert!(broker.has_topic("t-b"));
}

// create_topics is atomic for duplicate checks: duplicate names in the batch
// fail and no topic from the call is inserted.
#[tokio::test]
async fn create_topics_batch_duplicate_is_rejected_atomically() {
    let broker = TopicBroker::<u64>::new();
    let dup = TopicName::parse("dup").unwrap();
    let result = broker.create_topics(
        vec![
            (dup.clone(), TopicOptions::default()),
            (dup.clone(), TopicOptions::default()),
        ],
        InMemoryBackend,
    );
    match result {
        Err(Error::TopicAlreadyExists { topic }) => assert_eq!(topic, dup),
        _ => panic!("expected TopicAlreadyExists"),
    }
    assert!(!broker.has_topic("dup"));
}

// remove_topic closes the topic (publish returns Closed, recv returns Closed)
// and removes it from the broker.
#[tokio::test]
async fn remove_topic_closes_and_removes() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("removable", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let mut sub = handle
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    handle.publish(Arc::new(1)).await.unwrap();

    assert!(broker.remove_topic("removable"));
    assert!(!broker.has_topic("removable"));

    // Publish should fail with Closed.
    match handle.publish(Arc::new(2)).await {
        Err(Error::TopicClosed) => {}
        other => panic!("expected PublishError::Closed, got {:?}", other),
    }

    // Drain any buffered message, then expect Closed.
    loop {
        match sub.recv().await {
            Ok(RecvItem::Message(_)) => continue,
            Err(Error::SubscriptionClosed) => break,
            other => panic!("expected RecvError::Closed, got {:?}", other),
        }
    }
}

// remove_topic returns false when the topic does not exist.
#[tokio::test]
async fn remove_topic_returns_false_for_missing() {
    let broker = TopicBroker::<u64>::new();
    assert!(!broker.remove_topic("nonexistent"));
}

// After removing a topic, recreating it with the same name yields an
// independent topic that does not share state with the old one.
#[tokio::test]
async fn remove_topic_allows_recreation_with_same_name() {
    let broker = TopicBroker::<u64>::new();
    let old_handle = broker
        .create_topic("reuse", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    old_handle.publish(Arc::new(1)).await.unwrap();
    _ = broker.remove_topic("reuse");

    // Recreate -- should be an independent topic.
    let new_handle = broker
        .create_topic("reuse", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    let mut sub = new_handle
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    new_handle.publish(Arc::new(42)).await.unwrap();
    new_handle.close();

    let mut received = Vec::new();
    while let Ok(RecvItem::Message(env)) = sub.recv().await {
        received.push(*env.payload);
    }
    assert_eq!(received, vec![42]);
}

// topic_names returns the names of all currently registered topics.
#[tokio::test]
async fn topic_names_returns_all_names() {
    let broker = TopicBroker::<u64>::new();
    _ = broker
        .create_topic("alpha", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    _ = broker
        .create_topic("beta", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    _ = broker
        .create_topic("gamma", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let mut names: Vec<String> = broker
        .topic_names()
        .into_iter()
        .map(|n| n.to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["alpha", "beta", "gamma"]);
}

// close_all closes every topic in the broker; subsequent publishes return
// Closed and the broker is empty.
#[tokio::test]
async fn close_all_closes_every_topic() {
    let broker = TopicBroker::<u64>::new();
    let h1 = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    let h2 = broker
        .create_topic("t2", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    broker.close_all();

    match h1.publish(Arc::new(1)).await {
        Err(Error::TopicClosed) => {}
        other => panic!("expected Closed, got {:?}", other),
    }
    match h2.publish(Arc::new(2)).await {
        Err(Error::TopicClosed) => {}
        other => panic!("expected Closed, got {:?}", other),
    }

    // Broker should be empty.
    assert!(broker.topic_names().is_empty());
}

// Registering with a closed tracker resolves immediately as TopicClosed
// instead of leaving a pending entry behind without a timeout worker.
#[tokio::test]
async fn tracked_publish_tracker_register_after_close_resolves_immediately() {
    let tracker = TrackedPublishTracker::new();
    tracker.close_all();

    let permit = TrackedPublishPermit::from_tokio_owned(
        Arc::new(Semaphore::new(1))
            .acquire_owned()
            .await
            .expect("semaphore should not be closed"),
    );

    let receipt = tracker.register(1, Duration::from_secs(30), permit);

    assert_eq!(receipt.message_id(), 1);
    assert_eq!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::TopicClosed
    );
}

// =========================================================================
// TrackedPublishTracker consensus (`all`-mode) primitives
//
// These exercise the tracker primitive directly
// =========================================================================

fn consensus_permit_from(sem: &Arc<Semaphore>) -> TrackedPublishPermit {
    TrackedPublishPermit::from_tokio_owned(
        sem.clone()
            .try_acquire_owned()
            .expect("semaphore permit available"),
    )
}

fn consensus_permit() -> TrackedPublishPermit {
    consensus_permit_from(&Arc::new(Semaphore::new(1)))
}

fn subscriber_set(ids: impl IntoIterator<Item = u64>) -> HashSet<BroadcastSubscriberId> {
    ids.into_iter().map(BroadcastSubscriberId).collect()
}

// A consensus entry resolves as Ack only once every required subscriber has acked,
// and further acks for that message are no longer tracked.
#[tokio::test]
async fn consensus_resolves_ack_only_after_all_subscribers_ack() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        7,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        7,
    );

    assert_eq!(
        tracker.resolve_ack_from(7, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );
    assert_eq!(
        tracker.resolve_ack_from(7, BroadcastSubscriberId(2)),
        AckFromResult::Resolved
    );
    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);

    assert_eq!(
        tracker.resolve_ack_from(7, BroadcastSubscriberId(1)),
        AckFromResult::NotTracked
    );
}

// A repeated ack from the same subscriber must not falsely complete the consensus.
#[tokio::test]
async fn consensus_duplicate_ack_does_not_complete() {
    let tracker = TrackedPublishTracker::new();
    let _receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        1,
    );

    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(2)),
        AckFromResult::Resolved
    );
}

/// Scenario: A non-member acknowledges a consensus entry before its required members.
/// Guarantees: The unrelated Ack does not advance or falsely complete consensus.
#[tokio::test]
async fn consensus_ack_from_non_member_does_not_advance() {
    let tracker = TrackedPublishTracker::new();
    let _receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        1,
    );

    // A non-member ack is a no-op and does not advance consensus.
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(99)),
        AckFromResult::StillPending
    );

    // Both genuine members must still ack for the entry to resolve.
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(2)),
        AckFromResult::Resolved
    );
}

/// Scenario: Required, already-Acked, and unknown subscribers Nack consensus entries.
/// Guarantees: Nack results distinguish Resolved, NotRequired, and NotTracked cases.
#[tokio::test]
async fn consensus_nack_from_respects_pending_membership() {
    let tracker = TrackedPublishTracker::new();
    let _receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        1,
    );

    // Subscriber 1 acks, leaving the pending set {2}.
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );

    // Subscriber 1's later Nack is ignored: it no longer requires the message.
    assert_eq!(
        tracker.resolve_nack_from(1, BroadcastSubscriberId(1), Arc::from("retraction")),
        NackFromResult::NotRequired
    );

    // Subscriber 2 still requires the message: its Nack resolves the entry.
    assert_eq!(
        tracker.resolve_nack_from(1, BroadcastSubscriberId(2), Arc::from("rejected")),
        NackFromResult::Resolved
    );

    // Once resolved (and removed) the message id is no longer tracked.
    assert_eq!(
        tracker.resolve_nack_from(1, BroadcastSubscriberId(2), Arc::from("again")),
        NackFromResult::NotTracked
    );
    assert_eq!(
        tracker.resolve_nack_from(999, BroadcastSubscriberId(1), Arc::from("unknown")),
        NackFromResult::NotTracked
    );

    let first_receipt = tracker.register(2, Duration::from_secs(30), consensus_permit());
    assert_eq!(
        tracker.resolve_nack_from(2, BroadcastSubscriberId(1), Arc::from("wrong mode")),
        NackFromResult::NotTracked
    );
    assert!(tracker.resolve(2, TrackedPublishOutcome::Ack));
    assert_eq!(
        first_receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Ack
    );
}

/// Scenario: Consensus registration receives an empty eligible-subscriber set.
/// Guarantees: The receipt Nacks immediately without leaving a tracked entry.
#[tokio::test]
async fn consensus_empty_set_resolves_nack_immediately() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        HashSet::new(),
        1,
    );

    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { reason }
            if reason.as_ref() == "broadcast publish had no eligible subscribers"
    ));
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::NotTracked
    );
}

// Acking an unknown message id is reported as not-tracked.
#[tokio::test]
async fn consensus_resolve_ack_from_unknown_message_not_tracked() {
    let tracker = TrackedPublishTracker::new();
    assert_eq!(
        tracker.resolve_ack_from(99, BroadcastSubscriberId(1)),
        AckFromResult::NotTracked
    );
}

// resolve_ack_from is consensus-only: a first-wins (`First`-kind) entry reports
// not-tracked and is left pending, so the first-wins resolve path still works.
#[tokio::test]
async fn resolve_ack_from_first_kind_entry_is_not_tracked() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register(1, Duration::from_secs(30), consensus_permit());

    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::NotTracked
    );
    // Still pending: the first-wins path resolves it.
    assert!(tracker.resolve(1, TrackedPublishOutcome::Ack));
    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

// A required subscriber disappearing nacks its outstanding consensus entries.
#[tokio::test]
async fn consensus_subscriber_disappearance_nacks_outstanding() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        5,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        5,
    );

    tracker.nack_pending_for_subscriber(
        BroadcastSubscriberId(2),
        Arc::from("subscriber disconnected"),
    );

    match receipt.wait_for_outcome().await {
        TrackedPublishOutcome::Nack { reason } => assert_eq!(&*reason, "subscriber disconnected"),
        other => panic!("expected Nack, got {other:?}"),
    }
    assert_eq!(
        tracker.resolve_ack_from(5, BroadcastSubscriberId(1)),
        AckFromResult::NotTracked
    );
}

// Disconnecting a subscriber only nacks entries that still require it.
#[tokio::test]
async fn consensus_disappearance_only_nacks_entries_requiring_subscriber() {
    let tracker = TrackedPublishTracker::new();
    let r1 = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1]),
        1,
    );
    let r2 = tracker.register_consensus(
        2,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([2]),
        2,
    );

    tracker.nack_pending_for_subscriber(BroadcastSubscriberId(1), Arc::from("gone"));

    assert!(matches!(
        r1.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
    assert_eq!(
        tracker.resolve_ack_from(2, BroadcastSubscriberId(2)),
        AckFromResult::Resolved
    );
    assert_eq!(r2.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

/// Scenario: A lag threshold divides one subscriber's skipped and readable messages.
/// Guarantees: Only required messages below the sequence threshold resolve as Nack.
#[tokio::test]
async fn consensus_nack_owed_before_respects_seq_threshold() {
    let tracker = TrackedPublishTracker::new();
    // Message at seq 3 requires subscriber 1 and was skipped by the lag.
    let skipped = tracker.register_consensus(
        10,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1]),
        3,
    );
    // Message at the threshold also requires subscriber 1 but is still readable.
    let readable = tracker.register_consensus(
        11,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1]),
        5,
    );

    // Subscriber 1 lagged: its next read position is seq 5, so only seq < 5 is
    // unrecoverable.
    tracker.nack_owed_before(
        BroadcastSubscriberId(1),
        5,
        Arc::from("lagged past message"),
    );

    match skipped.wait_for_outcome().await {
        TrackedPublishOutcome::Nack { reason } => assert_eq!(&*reason, "lagged past message"),
        other => panic!("expected Nack for skipped message, got {other:?}"),
    }

    // The readable entry is untouched and still resolves on ack.
    assert_eq!(
        tracker.resolve_ack_from(11, BroadcastSubscriberId(1)),
        AckFromResult::Resolved
    );
    assert_eq!(
        readable.wait_for_outcome().await,
        TrackedPublishOutcome::Ack
    );
}
/// Scenario: The generic resolver Nacks an entry after one consensus Ack.
/// Guarantees: A terminal generic Nack overrides the still-pending consensus.
#[tokio::test]
async fn consensus_single_resolve_nack_overrides_consensus() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        1,
    );

    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );
    assert!(tracker.resolve(
        1,
        TrackedPublishOutcome::Nack {
            reason: Arc::from("boom")
        }
    ));
    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(2)),
        AckFromResult::NotTracked
    );
}

// First terminal transition wins: an ack that completes the consensus makes a
// later disconnect of the (already satisfied) subscriber a no-op.
#[tokio::test]
async fn consensus_ack_completion_beats_late_disconnect() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1]),
        1,
    );

    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::Resolved
    );
    tracker.nack_pending_for_subscriber(BroadcastSubscriberId(1), Arc::from("late"));
    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

// Registering a consensus entry against a closed tracker resolves immediately.
#[tokio::test]
async fn consensus_register_after_close_resolves_topic_closed() {
    let tracker = TrackedPublishTracker::new();
    tracker.close_all();
    let receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1]),
        1,
    );
    assert_eq!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::TopicClosed
    );
}

// The in-flight permit is released exactly once the consensus entry resolves.
#[tokio::test]
async fn consensus_releases_permit_on_resolution() {
    let sem = Arc::new(Semaphore::new(1));
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit_from(&sem),
        subscriber_set([1]),
        1,
    );

    assert_eq!(sem.available_permits(), 0);
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::Resolved
    );
    let _ = receipt.wait_for_outcome().await;
    assert_eq!(sem.available_permits(), 1);
}

// =========================================================================
// TopicSet
// =========================================================================

// Inserting a handle into a TopicSet and retrieving it by local name returns
// the correct underlying topic.
#[tokio::test]
async fn topic_set_insert_and_get() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("pipeline-1");
    _ = set.insert("output", handle);

    let retrieved = set.get("output");
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().name().as_ref(), "t1");
}

// Getting a name that was never inserted into the TopicSet returns None.
#[tokio::test]
async fn topic_set_get_missing_returns_none() {
    let set = TopicSet::<u64>::new("empty-set");
    assert!(set.get("nonexistent").is_none());
}

// get_required on TopicSet returns UnknownTopic when local alias is missing.
#[tokio::test]
async fn topic_set_get_required_returns_error_for_missing() {
    let set = TopicSet::<u64>::new("empty-set");
    let missing = "missing-local";
    match set.get_required(missing) {
        Err(Error::UnknownTopic { topic }) => assert_eq!(topic, missing),
        _ => panic!("expected UnknownTopic"),
    }
}

// Removing an entry from a TopicSet returns the handle and makes subsequent
// get calls return None.
#[tokio::test]
async fn topic_set_remove() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("p1");
    _ = set.insert("output", handle);
    assert!(set.contains("output"));

    let removed = set.remove("output");
    assert!(removed.is_some());
    assert!(!set.contains("output"));
}

// Removing a topic from a TopicSet does not close the underlying topic; the
// original handle can still publish.
#[tokio::test]
async fn topic_set_remove_does_not_close_topic() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("p1");
    _ = set.insert("output", handle.clone());

    // Remove from set.
    _ = set.remove("output");

    // Topic should still be usable via the original handle.
    handle.publish(Arc::new(42)).await.unwrap();
}

// Inserting a second handle under the same local name replaces the first and
// returns the previous handle.
#[tokio::test]
async fn topic_set_insert_overwrites() {
    let broker = TopicBroker::<u64>::new();
    let h1 = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    let h2 = broker
        .create_topic("t2", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("p1");
    assert!(set.insert("output", h1).is_none());

    let prev = set.insert("output", h2);
    assert!(prev.is_some());
    assert_eq!(prev.unwrap().name().as_ref(), "t1");

    // Current should point to t2.
    assert_eq!(set.get("output").unwrap().name().as_ref(), "t2");
}

// topic_names on a TopicSet returns the local alias names, not the underlying
// topic names.
#[tokio::test]
async fn topic_set_topic_names() {
    let broker = TopicBroker::<u64>::new();
    let h1 = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();
    let h2 = broker
        .create_topic("t2", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("p1");
    _ = set.insert("alpha", h1);
    _ = set.insert("beta", h2);

    let mut names: Vec<String> = set
        .topic_names()
        .into_iter()
        .map(|n| n.to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["alpha", "beta"]);
}

// Handles fetched from a TopicSet can still create tracked publishers.
#[tokio::test]
async fn topic_set_tracked_publisher() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("p1");
    _ = set.insert("output", handle);

    let handle = set.get("output").unwrap();
    let pub_handle = handle.tracked_publisher();

    let mut sub = handle
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();

    let receipt = pub_handle.publish(Arc::new(99u64)).await.unwrap();

    let env = match sub.recv().await.unwrap() {
        RecvItem::Message(e) => e,
        _ => panic!(),
    };

    sub.ack(env.id).unwrap();

    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

// A TopicSet's name matches the value provided at construction.
#[tokio::test]
async fn topic_set_name() {
    let set = TopicSet::<u64>::new("my-pipeline");
    assert_eq!(set.name(), "my-pipeline");
}

// Cloning a TopicSet shares the underlying state: an insert on one clone is
// visible from the other.
#[tokio::test]
async fn topic_set_clone_shares_state() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set1 = TopicSet::new("p1");
    let set2 = set1.clone();

    _ = set1.insert("output", handle);

    // set2 should see the insert from set1.
    assert!(set2.contains("output"));
    assert_eq!(set2.len(), 1);
}

// len() and is_empty() accurately reflect the number of entries in the
// TopicSet.
#[tokio::test]
async fn topic_set_len_and_is_empty() {
    let broker = TopicBroker::<u64>::new();
    let handle = broker
        .create_topic("t1", TopicOptions::default(), InMemoryBackend)
        .unwrap();

    let set = TopicSet::new("p1");
    assert!(set.is_empty());
    assert_eq!(set.len(), 0);

    _ = set.insert("output", handle);
    assert!(!set.is_empty());
    assert_eq!(set.len(), 1);
}

/// Scenario: A delayed tracked publisher commits after the ring wraps onto its slot.
/// Guarantees: The stale message cannot overwrite newer data and resolves promptly as Nack.
#[tokio::test]
async fn broadcast_ring_stale_commit_does_not_overwrite_newer_wrapped_sequence() {
    let ring = FastBroadcastRing::new(2);
    let stale_seq = ring.reserve_seq();
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        stale_seq,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1]),
        stale_seq,
    );

    let next_seq = ring.reserve_seq();
    assert!(ring.commit_slot(
        next_seq,
        Envelope {
            id: next_seq,
            tracked: false,
            payload: Arc::new(next_seq),
        },
    ));

    let wrapped_seq = ring.reserve_seq();
    assert!(ring.commit_slot(
        wrapped_seq,
        Envelope {
            id: wrapped_seq,
            tracked: false,
            payload: Arc::new(wrapped_seq),
        },
    ));

    let committed = ring.commit_slot(
        stale_seq,
        Envelope {
            id: stale_seq,
            tracked: true,
            payload: Arc::new(stale_seq),
        },
    );
    assert!(!committed);
    if !committed {
        let _ = tracker.resolve(
            stale_seq,
            TrackedPublishOutcome::Nack {
                reason: Arc::from("broadcast message was overtaken before ring commit"),
            },
        );
    }

    match ring.try_read(wrapped_seq) {
        BroadcastReadResult::Ready(envelope) => {
            assert_eq!(envelope.id, wrapped_seq);
            assert_eq!(*envelope.payload, wrapped_seq);
        }
        _ => panic!("wrapped sequence should remain readable"),
    }
    assert!(matches!(
        receipt.wait_for_outcome().await,
        TrackedPublishOutcome::Nack { .. }
    ));
}

/// Scenario: One member Acks while another member still keeps consensus pending.
/// Guarantees: A later disconnect cannot Nack the member's completed contribution.
#[tokio::test]
async fn consensus_disconnect_does_not_nack_completed_ack() {
    let tracker = TrackedPublishTracker::new();
    let receipt = tracker.register_consensus(
        1,
        Duration::from_secs(30),
        consensus_permit(),
        subscriber_set([1, 2]),
        1,
    );

    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(1)),
        AckFromResult::StillPending
    );
    tracker.nack_pending_for_subscriber(BroadcastSubscriberId(1), Arc::from("disconnected"));
    assert_eq!(
        tracker.resolve_ack_from(1, BroadcastSubscriberId(2)),
        AckFromResult::Resolved
    );
    assert_eq!(receipt.wait_for_outcome().await, TrackedPublishOutcome::Ack);
}

/// Scenario: A `BalancedOnly` topic is inspected before any group subscribes, after subscribing
/// and publishing two messages, and after receiving one message.
/// Guarantees: Unsubscribed topics report no groups, balanced subscriptions return `None` for
/// broadcast unread, and `queue_depth` tracks buffered vs consumed messages accurately.
#[tokio::test]
async fn topic_metrics_snapshot_reports_balanced_queue_depth_and_capacity() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_in_memory_topic(
            "balanced-metrics",
            TopicOptions::BalancedOnly { capacity: 3 },
        )
        .unwrap();

    // No consumer group subscribed yet.
    let initial = topic.metrics_snapshot().unwrap();
    assert!(initial.balanced_groups.is_empty());
    assert!(initial.broadcast.is_none());

    let mut sub = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("workers"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    assert_eq!(sub.broadcast_unread_messages(), None);

    topic.publish(Arc::new(1)).await.unwrap();
    topic.publish(Arc::new(2)).await.unwrap();

    let after_publish = topic.metrics_snapshot().unwrap();
    assert_eq!(after_publish.balanced_groups.len(), 1);
    assert_eq!(after_publish.balanced_groups[0].group, "workers".into());
    assert_eq!(after_publish.balanced_groups[0].queue_depth, 2);
    assert_eq!(after_publish.balanced_groups[0].capacity, 3);

    let _ = sub.recv().await.unwrap();
    let after_recv = topic.metrics_snapshot().unwrap();
    assert_eq!(after_recv.balanced_groups[0].queue_depth, 1);
    assert_eq!(after_recv.balanced_groups[0].capacity, 3);
}

/// Scenario: Fast and slow subscribers read from a 3-capacity (4-slot aligned) `BroadcastOnly`
/// ring while 6 messages are published, causing the slow subscriber to lag.
/// Guarantees: `retained_messages` stays occupied after fast consumption, and each subscriber's
/// `broadcast_unread_messages` tracks its own cursor and remaining retained messages after lag.
#[tokio::test]
async fn topic_metrics_snapshot_and_unread_track_broadcast_retention_and_lag() {
    let broker = TopicBroker::<u64>::new();
    // Requested capacity 3 rounds up to power-of-two ring capacity 4.
    let topic = broker
        .create_in_memory_topic(
            "broadcast-metrics",
            TopicOptions::BroadcastOnly {
                capacity: 3,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut fast_sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut slow_sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    let empty = topic.metrics_snapshot().unwrap();
    assert!(empty.balanced_groups.is_empty());
    let ring = empty.broadcast.unwrap();
    assert_eq!(ring.retained_messages, 0);
    assert_eq!(ring.capacity, 4);
    assert_eq!(fast_sub.broadcast_unread_messages(), Some(0));
    assert_eq!(slow_sub.broadcast_unread_messages(), Some(0));

    for i in 1..=2 {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    let _ = fast_sub.recv().await.unwrap();
    let _ = fast_sub.recv().await.unwrap();

    // Retained slots stay occupied even after fast_sub consumed them.
    let mid = topic.metrics_snapshot().unwrap().broadcast.unwrap();
    assert_eq!(mid.retained_messages, 2);
    assert_eq!(mid.capacity, 4);
    assert_eq!(fast_sub.broadcast_unread_messages(), Some(0));
    assert_eq!(slow_sub.broadcast_unread_messages(), Some(2));

    // Overwrite ring past capacity (total 6 publishes into 4-slot ring).
    for i in 3..=6 {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    let full = topic.metrics_snapshot().unwrap().broadcast.unwrap();
    assert_eq!(full.retained_messages, 4);
    assert_eq!(full.capacity, 4);
    assert_eq!(fast_sub.broadcast_unread_messages(), Some(4));
    // slow_sub missed 2 messages outside the 4-slot retained window; 4 remain available.
    assert_eq!(slow_sub.broadcast_unread_messages(), Some(4));

    assert!(matches!(
        slow_sub.recv().await.unwrap(),
        RecvItem::Lagged { missed: 2 }
    ));
    assert_eq!(slow_sub.broadcast_unread_messages(), Some(4));
    assert!(matches!(
        slow_sub.recv().await.unwrap(),
        RecvItem::Message(_)
    ));
    assert_eq!(slow_sub.broadcast_unread_messages(), Some(3));
}

/// Scenario: A subscriber on a 2-slot `BroadcastOnly` topic with `on_lag: Disconnect` falls
/// behind 4 published messages and observes `RecvItem::Lagged`.
/// Guarantees: After lag disconnection, `broadcast_unread_messages` reports `Some(0)`.
#[tokio::test]
async fn broadcast_disconnect_on_lag_reports_zero_unread_after_lag() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_in_memory_topic(
            "broadcast-disconnect-metrics",
            TopicOptions::BroadcastOnly {
                capacity: 2,
                on_lag: TopicBroadcastOnLagPolicy::Disconnect,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    for i in 1..=4 {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    assert!(matches!(
        sub.recv().await.unwrap(),
        RecvItem::Lagged { missed: 2 }
    ));
    assert_eq!(sub.broadcast_unread_messages(), Some(0));
}

/// Scenario: A `Mixed` topic has two independent balanced consumer groups (`g1` consuming, `g2`
/// idle) alongside a broadcast ring.
/// Guarantees: `metrics_snapshot` reports each balanced group's `queue_depth` and `capacity`
/// independently while sharing the broadcast ring retention snapshot.
#[tokio::test]
async fn mixed_topic_metrics_snapshot_reports_all_balanced_groups_and_broadcast_ring() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_in_memory_topic(
            "mixed-metrics",
            TopicOptions::Mixed {
                balanced_capacity: 5,
                broadcast_capacity: 4,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut g1 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g1"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let _g2 = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::from("g2"),
            },
            SubscriberOptions::default(),
        )
        .unwrap();
    let _b = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    topic.publish(Arc::new(1)).await.unwrap();
    topic.publish(Arc::new(2)).await.unwrap();
    let _ = g1.recv().await.unwrap();

    let snap = topic.metrics_snapshot().unwrap();
    assert_eq!(snap.balanced_groups.len(), 2);
    let g1_snap = snap
        .balanced_groups
        .iter()
        .find(|g| g.group == "g1".into())
        .unwrap();
    let g2_snap = snap
        .balanced_groups
        .iter()
        .find(|g| g.group == "g2".into())
        .unwrap();
    assert_eq!(g1_snap.queue_depth, 1);
    assert_eq!(g1_snap.capacity, 5);
    assert_eq!(g2_snap.queue_depth, 2);
    assert_eq!(g2_snap.capacity, 5);

    let ring = snap.broadcast.unwrap();
    assert_eq!(ring.retained_messages, 2);
    assert_eq!(ring.capacity, 4);
}

/// Scenario: `FastBroadcastRing` sequences are reserved out of order, committed out of order,
/// and reserved past ring capacity (wrapping) without immediate commits.
/// Guarantees: Uncommitted reservations are excluded from `retained_messages` and
/// `unread_messages_from`, wrapping reservations advance the lower bound without underflow.
#[test]
fn broadcast_ring_metrics_and_unread_ignore_uncommitted_reservations() {
    let ring = FastBroadcastRing::<u64>::new(4);
    let env = |id| Envelope {
        id,
        tracked: false,
        payload: Arc::new(id),
    };

    // Reserved seq 1 is not committed yet.
    let seq1 = ring.reserve_seq();
    assert_eq!(seq1, 1);
    assert_eq!(ring.metrics_snapshot().retained_messages, 0);
    assert_eq!(ring.unread_messages_from(1, false), 0);

    // Out-of-order commit: seq 2 commits while seq 1 is still uncommitted.
    let seq2 = ring.reserve_seq();
    assert_eq!(seq2, 2);
    assert!(ring.commit_slot(seq2, env(2)));
    assert_eq!(ring.metrics_snapshot().retained_messages, 1);
    assert_eq!(ring.unread_messages_from(1, false), 1);

    // Completing seq 1 fills the gap.
    assert!(ring.commit_slot(seq1, env(1)));
    assert_eq!(ring.metrics_snapshot().retained_messages, 2);
    assert_eq!(ring.unread_messages_from(1, false), 2);

    // Fill remaining ring capacity (3, 4), then reserve wrapping seq 5 without committing.
    ring.publish(env(3));
    ring.publish(env(4));
    assert_eq!(ring.metrics_snapshot().retained_messages, 4);
    assert_eq!(ring.unread_messages_from(1, false), 4);

    let seq5 = ring.reserve_seq();
    assert_eq!(seq5, 5);
    // `try_read(1)` already lags past seq 1; only 2..=4 remain readable.
    assert_eq!(ring.unread_messages_from(1, false), 3);

    // Reserving an entire window ahead of committed_seq must return 0 without underflow.
    let seq6 = ring.reserve_seq();
    let seq7 = ring.reserve_seq();
    let seq8 = ring.reserve_seq();
    assert_eq!(ring.unread_messages_from(1, false), 0);

    assert!(ring.commit_slot(seq5, env(5)));
    assert_eq!(ring.unread_messages_from(1, false), 1);
    assert!(ring.commit_slot(seq6, env(6)));
    assert!(ring.commit_slot(seq7, env(7)));
    assert!(ring.commit_slot(seq8, env(8)));
    assert_eq!(ring.unread_messages_from(1, false), 4);
}

/// Scenario: Sequence 1 is reserved and left uncommitted while sequences 2..=12 are reserved
/// and committed in a 4-slot ring, followed by a late `commit_slot(1)` call.
/// Guarantees: Evicted pending reservations are pruned from `pending`, `commit_slot(1)` returns
/// `false`, and `unread_messages_from` remains bounded and accurate without slot scans.
#[test]
fn broadcast_ring_evicted_reservation_pruned_and_late_commit_safe() {
    let ring = FastBroadcastRing::<u64>::new(4);
    let env = |id| Envelope {
        id,
        tracked: false,
        payload: Arc::new(id),
    };

    // Reserve seq 1 and leave it uncommitted while advancing well past capacity.
    let seq1 = ring.reserve_seq();
    assert_eq!(seq1, 1);
    for expected in 2..=12 {
        let seq = ring.reserve_seq();
        assert_eq!(seq, expected);
        assert!(ring.commit_slot(seq, env(seq)));
    }

    assert_eq!(ring.unread_messages_from(1, false), 4);
    assert_eq!(ring.unread_messages_from(9, false), 4);
    assert_eq!(ring.unread_messages_from(10, false), 3);

    // Late commit for evicted seq 1 is rejected and must not affect unread counts.
    assert!(!ring.commit_slot(seq1, env(1)));
    assert_eq!(ring.unread_messages_from(1, false), 4);
}

/// Scenario: A 2-slot ring interleaves pending reservations and commits across ring wraps
/// (seq 1 pending, 2 committed, 3/4 reserved, 3 committed, 5 reserved, 4 committed).
/// Guarantees: Each `unread_messages_from` snapshot sees one atomic window and never
/// double-counts slots from different ring generations.
#[test]
fn broadcast_ring_concurrent_wrap_never_double_counts_generations() {
    let ring = FastBroadcastRing::<u64>::new(2);
    let env = |id| Envelope {
        id,
        tracked: false,
        payload: Arc::new(id),
    };

    // Capacity 2: seq 1 pending, seq 2 committed => at most 1 readable throughout.
    let seq1 = ring.reserve_seq();
    let seq2 = ring.reserve_seq();
    assert_eq!(seq1, 1);
    assert_eq!(seq2, 2);
    assert!(ring.commit_slot(seq2, env(2)));
    assert_eq!(ring.unread_messages_from(1, false), 1);

    // Reserving 3 and 4 shifts retained window to [3, 4], excluding committed seq 2.
    let seq3 = ring.reserve_seq();
    let seq4 = ring.reserve_seq();
    assert_eq!(seq3, 3);
    assert_eq!(seq4, 4);
    assert_eq!(ring.unread_messages_from(1, false), 0);

    // Committing 3 makes only seq 3 readable in [3, 4] (seq 4 still pending).
    assert!(ring.commit_slot(seq3, env(3)));
    assert_eq!(ring.unread_messages_from(1, false), 1);

    // Reserving 5 shifts retained window to [4, 5], excluding committed seq 3.
    let seq5 = ring.reserve_seq();
    assert_eq!(seq5, 5);
    assert_eq!(ring.unread_messages_from(1, false), 0);

    // Committing 4 makes only seq 4 readable in [4, 5] (seq 5 still pending).
    assert!(ring.commit_slot(seq4, env(4)));
    assert_eq!(ring.unread_messages_from(1, false), 1);
}

/// Scenario: A publisher pauses inside `commit_slot` at `seq_state` after writing the slot, while a
/// concurrent reader calls `try_read` and then `unread_messages_from`.
/// Guarantees: The slot lock stays held until sequence bookkeeping updates, preventing any reader
/// from observing `Ready` while `unread_messages_from` still reports zero unread.
#[test]
fn broadcast_ring_commit_updates_bookkeeping_before_releasing_slot_lock() {
    const WAIT_DEADLINE: Duration = Duration::from_secs(5);

    let ring = Arc::new(FastBroadcastRing::<u64>::new(4));
    let env = |id| Envelope {
        id,
        tracked: false,
        payload: Arc::new(id),
    };

    let seq = ring.reserve_seq();
    assert_eq!(seq, 1);

    // Hold `seq_state` so the publisher stalls at sequence bookkeeping inside `commit_slot`.
    let mut seq_guard = Some(ring.lock_seq_state_for_test());
    let mut pub_handle = None;
    let mut sub_handle = None;

    let outcome: Result<(), String> = (|| {
        let guard = seq_guard.as_ref().expect("seq_guard is held");
        if guard.committed_seq() != 0 || !guard.is_seq_pending(seq) {
            return Err(format!(
                "expected seq {seq} pending with committed_seq == 0, got committed_seq={}, pending={}",
                guard.committed_seq(),
                guard.is_seq_pending(seq),
            ));
        }

        let (pub_started_tx, pub_started_rx) = std::sync::mpsc::sync_channel(1);
        let pub_ring = Arc::clone(&ring);
        pub_handle = Some(std::thread::spawn(move || {
            let _ = pub_started_tx.send(());
            pub_ring.commit_slot(seq, env(1))
        }));

        pub_started_rx.recv_timeout(WAIT_DEADLINE).map_err(|err| {
            format!("publisher failed to signal start within {WAIT_DEADLINE:?}: {err}")
        })?;

        // Wait with a bounded deadline for the publisher to acquire the slot lock inside `commit_slot`.
        let deadline = std::time::Instant::now() + WAIT_DEADLINE;
        let mut polls = 0u32;
        loop {
            let slot_state = ring.is_slot_populated_if_unlocked_for_test(seq);
            match slot_state {
                None => break,
                Some(true) => {
                    return Err(
                        "slot lock was released while sequence bookkeeping was still pending"
                            .to_string(),
                    );
                }
                Some(false) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(format!(
                            "timed out after {WAIT_DEADLINE:?} waiting for publisher to hold slot \
                             lock while seq_state was locked (last unlocked slot populated state: \
                             {slot_state:?})"
                        ));
                    }
                    if polls < 64 {
                        polls += 1;
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }

        // Spawn a reader while `seq_state` (and the slot lock) are still held.
        let (reader_started_tx, reader_started_rx) = std::sync::mpsc::sync_channel(1);
        let reader_finished = Arc::new(AtomicBool::new(false));
        let reader_ring = Arc::clone(&ring);
        let reader_finished_flag = Arc::clone(&reader_finished);
        sub_handle = Some(std::thread::spawn(move || {
            let _ = reader_started_tx.send(());
            let read = reader_ring.try_read(seq);
            reader_finished_flag.store(true, Ordering::Release);
            let unread = reader_ring.unread_messages_from(seq, false);
            (read, unread)
        }));

        reader_started_rx
            .recv_timeout(WAIT_DEADLINE)
            .map_err(|err| {
                format!("reader failed to signal start within {WAIT_DEADLINE:?}: {err}")
            })?;

        for _ in 0..64 {
            let slot_state = ring.is_slot_populated_if_unlocked_for_test(seq);
            if slot_state.is_some() {
                return Err(format!(
                    "slot lock was released before sequence bookkeeping completed \
                     (observed unlocked slot populated state: {slot_state:?})"
                ));
            }
            if reader_finished.load(Ordering::Acquire) {
                return Err(
                    "subscriber read succeeded before sequence bookkeeping was updated".to_string(),
                );
            }
            std::thread::yield_now();
        }

        Ok(())
    })();

    // Release `seq_guard` and join all spawned workers before reporting any assertion failure.
    drop(seq_guard.take());
    let pub_result = pub_handle.map(|h| h.join());
    let sub_result = sub_handle.map(|h| h.join());

    if let Err(err) = outcome {
        panic!(
            "{err} (pub_join_ok={}, sub_join_ok={})",
            pub_result.as_ref().is_none_or(|r| r.is_ok()),
            sub_result.as_ref().is_none_or(|r| r.is_ok()),
        );
    }

    assert!(pub_result.expect("publisher thread was spawned").unwrap());
    let (read, unread) = sub_result.expect("subscriber thread was spawned").unwrap();
    assert!(matches!(read, BroadcastReadResult::Ready(e) if *e.payload == 1));
    assert_eq!(unread, 1);
}

/// Scenario: A 2-slot broadcast topic uses `on_lag: Disconnect` vs `DropOldest`, and 4 messages
/// are published before a subscriber at sequence 1 polls `recv()`.
/// Guarantees: `Disconnect` reports `0` unread messages once lagged past `oldest_retained` even
/// before `recv()` triggers disconnection, while `DropOldest` reports the `2` retained messages.
#[tokio::test]
async fn broadcast_unread_returns_zero_when_lagged_under_disconnect_policy() {
    let broker = TopicBroker::<u64>::new();
    let disconnect_topic = broker
        .create_in_memory_topic(
            "broadcast-unread-disconnect-lag",
            TopicOptions::BroadcastOnly {
                capacity: 2,
                on_lag: TopicBroadcastOnLagPolicy::Disconnect,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();
    let drop_oldest_topic = broker
        .create_in_memory_topic(
            "broadcast-unread-drop-oldest-lag",
            TopicOptions::BroadcastOnly {
                capacity: 2,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut disconnect_sub = disconnect_topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();
    let mut drop_oldest_sub = drop_oldest_topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    // First 2 messages fit inside capacity without lagging either subscriber.
    for i in 1..=2 {
        disconnect_topic.publish(Arc::new(i)).await.unwrap();
        drop_oldest_topic.publish(Arc::new(i)).await.unwrap();
    }
    assert_eq!(disconnect_sub.broadcast_unread_messages(), Some(2));
    assert_eq!(drop_oldest_sub.broadcast_unread_messages(), Some(2));

    // Publishing 3-4 overwrites 1-2, putting both subscribers at seq 1 behind oldest_retained (3).
    for i in 3..=4 {
        disconnect_topic.publish(Arc::new(i)).await.unwrap();
        drop_oldest_topic.publish(Arc::new(i)).await.unwrap();
    }
    assert_eq!(disconnect_sub.broadcast_unread_messages(), Some(0));
    assert_eq!(drop_oldest_sub.broadcast_unread_messages(), Some(2));

    // Subsequent recv() disconnects the Disconnect subscriber and advances DropOldest.
    assert!(matches!(
        disconnect_sub.recv().await.unwrap(),
        RecvItem::Lagged { missed: 2 }
    ));
    assert_eq!(disconnect_sub.broadcast_unread_messages(), Some(0));
    assert!(matches!(
        drop_oldest_sub.recv().await.unwrap(),
        RecvItem::Lagged { missed: 2 }
    ));
    assert_eq!(drop_oldest_sub.broadcast_unread_messages(), Some(2));
}

/// Scenario: Three messages are published to a broadcast subscriber that receives each via
/// `recv_delivery()` and holds the `Delivery` permit before calling `commit()`.
/// Guarantees: Unread exclusion starts as soon as a delivery is permitted, not when committed.
#[tokio::test]
async fn broadcast_unread_excludes_in_flight_permitted_delivery() {
    let broker = TopicBroker::<u64>::new();
    let topic = broker
        .create_in_memory_topic(
            "broadcast-in-flight-unread",
            TopicOptions::BroadcastOnly {
                capacity: 4,
                on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                ack_mode: TopicBroadcastAckMode::First,
            },
        )
        .unwrap();

    let mut sub = topic
        .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())
        .unwrap();

    for i in 1..=3 {
        topic.publish(Arc::new(i)).await.unwrap();
    }
    assert_eq!(sub.broadcast_unread_messages(), Some(3));

    // Holding a permitted delivery must exclude it from unread even before commit.
    let d1 = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(d) => d,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag"),
    };
    assert_eq!(sub.broadcast_unread_messages(), Some(2));
    d1.commit();
    assert_eq!(sub.broadcast_unread_messages(), Some(2));

    let d2 = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(d) => d,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag"),
    };
    assert_eq!(sub.broadcast_unread_messages(), Some(1));
    d2.commit();

    let d3 = match sub.recv_delivery().await.unwrap() {
        RecvDelivery::Message(d) => d,
        RecvDelivery::Lagged { .. } => panic!("unexpected lag"),
    };
    assert_eq!(sub.broadcast_unread_messages(), Some(0));
    d3.commit();
    assert_eq!(sub.broadcast_unread_messages(), Some(0));
}
