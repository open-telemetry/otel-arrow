// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Delays the deletion of entities until an export has collected their last metrics.

use otel_arrow_dfe_telemetry::otel_warn;
use otel_arrow_dfe_telemetry::registry::{EntityKey, TelemetryRegistryHandle};
use parking_lot::{Mutex, MutexGuard};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most entities that wait for their deletion. A blocked export never fails and keeps
/// the next one from starting, so without a limit the queue could grow forever.
const MAX_QUEUED: usize = 1024;

/// Deletes the entities of stopped components, with everything that is part of them, from
/// the telemetry registry.
///
/// An entity always stays for its grace period, unless the queue is full: then the oldest
/// one is deleted early. After the grace period, it is deleted by:
///
/// - the first export that starts after that and has collected its metrics, while a metrics
///   exporter is attached.
/// - [`Self::sweep`] otherwise, because nothing would ever export its metrics. This is also
///   the case after the exporter ended with an error.
///
/// There must be at most one exporter at a time. The configuration allows only one internal
/// telemetry receiver. With two, one could delete an entity while the other still has to
/// collect its last metrics.
#[derive(Debug)]
pub struct EntityDeleteQueue {
    registry: TelemetryRegistryHandle,
    grace: Duration,
    max_queued: usize,
    /// Never held while the registry is called.
    state: Mutex<QueueState>,
}

#[derive(Debug, Default)]
struct QueueState {
    exporters: usize,
    /// In the order of [`EntityDeleteQueue::push`], which is also that of the times.
    /// Entities are pushed before what they are part of.
    queue: VecDeque<QueuedEntity>,
    /// The number of entities ever queued.
    pushed: u64,
    /// The number of entities deleted early since the queue became full.
    deleted_early: usize,
}

#[derive(Debug)]
struct QueuedEntity {
    root: EntityKey,
    number: u64,
    at: Instant,
}

/// The queued entities that an export allows to delete, see [`EntityDeleteQueue::ready`].
#[derive(Debug)]
#[must_use = "pass it to `delete` once the export has collected the metrics"]
pub struct ReadyEntities {
    /// The number of the last one, or 0.
    last: u64,
}

/// Keeps queued entities until an export has collected their metrics. After it is dropped,
/// they are deleted when their grace period is over.
#[derive(Debug)]
#[must_use = "dropping the guard detaches the exporter"]
pub struct ExporterGuard {
    delete_queue: Arc<EntityDeleteQueue>,
}

impl EntityDeleteQueue {
    pub(crate) fn new(registry: TelemetryRegistryHandle, grace: Duration) -> Self {
        Self {
            registry,
            grace,
            max_queued: MAX_QUEUED,
            state: Mutex::default(),
        }
    }

    pub(crate) const fn registry(&self) -> &TelemetryRegistryHandle {
        &self.registry
    }

    /// Attaches the metrics exporter. Attach it before anything that it should export can
    /// stop.
    pub fn attach_exporter(self: &Arc<Self>) -> ExporterGuard {
        self.state.lock().exporters += 1;
        ExporterGuard {
            delete_queue: Arc::clone(self),
        }
    }

    /// Queues an entity for deletion. Its final metrics must have been handed to the metrics
    /// collector.
    pub(crate) fn push(&self, root: EntityKey) {
        // The time is read under the lock to keep the queue in order.
        self.push_with(root, Instant::now);
    }

    fn push_with(&self, root: EntityKey, now: impl FnOnce() -> Instant) {
        let mut state = self.state.lock();
        let at = now();
        state.pushed += 1;
        let number = state.pushed;
        state.queue.push_back(QueuedEntity { root, number, at });
        let excess = state.queue.len().saturating_sub(self.max_queued);
        let first = state.deleted_early == 0 && excess > 0;
        state.deleted_early += excess;
        self.delete_oldest(state, excess);
        if first {
            otel_warn!(
                "entity_delete_queue.full",
                limit = self.max_queued,
                message = "Too many stopped entities are queued; deleting the oldest early, their unexported metrics may be lost"
            );
        }
        // Without a grace period, nothing has to wait for the next sweep.
        self.sweep_at(at);
    }

    /// Returns the entities whose grace period is over. Call it before the export flushes
    /// or collects any metrics.
    pub fn ready(&self) -> ReadyEntities {
        self.ready_at(Instant::now())
    }

    fn ready_at(&self, now: Instant) -> ReadyEntities {
        let state = self.state.lock();
        let last = self.expired(&state, now).checked_sub(1);
        ReadyEntities {
            last: last.map_or(0, |last| state.queue[last].number),
        }
    }

    /// Deletes the given entities. Call it only after the export has collected their
    /// metrics. It does not have to be delivered yet.
    pub fn delete(&self, ready: ReadyEntities) {
        let state = self.state.lock();
        let count = state
            .queue
            .partition_point(|entity| entity.number <= ready.last);
        self.delete_oldest(state, count);
    }

    /// Deletes the entities whose grace period is over, unless an exporter is attached. Call
    /// it regularly for as long as the engine runs.
    pub fn sweep(&self) {
        self.sweep_at(Instant::now());
    }

    fn sweep_at(&self, now: Instant) {
        let state = self.state.lock();
        if state.exporters == 0 {
            let count = self.expired(&state, now);
            self.delete_oldest(state, count);
        }
    }

    /// Returns the number of entities whose grace period is over.
    fn expired(&self, state: &QueueState, now: Instant) -> usize {
        state
            .queue
            .partition_point(|entity| now.saturating_duration_since(entity.at) >= self.grace)
    }

    fn delete_oldest(&self, mut state: MutexGuard<'_, QueueState>, count: usize) {
        let entities: Vec<_> = state.queue.drain(..count).collect();
        let deleted_early = if state.queue.len() < self.max_queued {
            std::mem::take(&mut state.deleted_early)
        } else {
            0
        };
        drop(state);
        for entity in entities {
            self.registry.unregister_tree(entity.root);
        }
        if deleted_early > 0 {
            otel_warn!(
                "entity_delete_queue.recovered",
                deleted = deleted_early,
                message =
                    "The queue of stopped entities is no longer full; this many were deleted early"
            );
        }
    }
}

impl ExporterGuard {
    /// Returns the queue that the exporter is attached to.
    #[must_use]
    pub const fn delete_queue(&self) -> &Arc<EntityDeleteQueue> {
        &self.delete_queue
    }
}

impl Drop for ExporterGuard {
    fn drop(&mut self) {
        self.delete_queue.state.lock().exporters -= 1;
        self.delete_queue.sweep();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::{Engine, EntityOwner, Pipeline, PipelineGroup};
    use otel_arrow_dfe_telemetry::Level;
    use otel_arrow_dfe_telemetry::testing::capture_events;

    fn delete_queue(grace: Duration) -> (Arc<EntityDeleteQueue>, EntityKey) {
        delete_queue_with_limit(grace, MAX_QUEUED)
    }

    fn delete_queue_with_limit(
        grace: Duration,
        max_queued: usize,
    ) -> (Arc<EntityDeleteQueue>, EntityKey) {
        let registry = TelemetryRegistryHandle::new();
        let engine = registry.register_entity(Engine {}, &[]);
        let mut delete_queue = EntityDeleteQueue::new(registry, grace);
        delete_queue.max_queued = max_queued;
        (Arc::new(delete_queue), engine)
    }

    fn register(delete_queue: &EntityDeleteQueue, engine: EntityKey) -> EntityKey {
        let id = "g".into();
        delete_queue
            .registry
            .register_entity(PipelineGroup { id, engine }, &[])
    }

    fn is_registered(delete_queue: &EntityDeleteQueue, key: EntityKey) -> bool {
        delete_queue.registry.entity(key).is_some()
    }

    fn register_pipeline(
        delete_queue: &Arc<EntityDeleteQueue>,
        engine: EntityKey,
    ) -> (EntityOwner, [EntityKey; 2]) {
        let id = "g".into();
        let group = PipelineGroup { id, engine };
        let group = Arc::new(EntityOwner::register(Arc::clone(delete_queue), group, None));
        let group_key = group.key();
        let pipeline = Pipeline {
            id: "p".into(),
            pipeline_group: group_key,
        };
        let pipeline = EntityOwner::register(Arc::clone(delete_queue), pipeline, Some(group));
        let keys = [pipeline.key(), group_key];
        (pipeline, keys)
    }

    /// Scenario: entities are queued before an export starts and while it runs. The first
    /// export collects its metrics, a second one does not, and a third one does.
    /// Guarantees: an export deletes only what was queued before it started, and one that
    /// collected nothing deletes nothing.
    #[test]
    fn deletes_what_was_queued_before_the_export() {
        let (delete_queue, engine) = delete_queue(Duration::ZERO);
        let _exporter = delete_queue.attach_exporter();
        let [before, during] = [(); 2].map(|()| register(&delete_queue, engine));

        delete_queue.push(before);
        let ready = delete_queue.ready();
        delete_queue.push(during);
        assert!(is_registered(&delete_queue, before));
        delete_queue.delete(ready);
        assert!(!is_registered(&delete_queue, before));
        assert!(is_registered(&delete_queue, during));

        let _failed = delete_queue.ready();
        assert!(is_registered(&delete_queue, during));
        delete_queue.delete(delete_queue.ready());
        assert!(!is_registered(&delete_queue, during));
        assert!(is_registered(&delete_queue, engine));
    }

    /// Scenario: two entities are queued ten seconds apart with a grace period of 30
    /// seconds, and exports start just before and at the end of each period.
    /// Guarantees: only an export that starts after the grace period of an entity deletes
    /// it.
    #[test]
    fn keeps_entities_for_the_grace_period() {
        let grace = Duration::from_secs(30);
        let (delete_queue, engine) = delete_queue(grace);
        let _exporter = delete_queue.attach_exporter();
        let [first, second] = [(); 2].map(|()| register(&delete_queue, engine));
        let start = Instant::now();
        let later = start + Duration::from_secs(10);
        delete_queue.push_with(first, || start);
        delete_queue.push_with(second, || later);

        delete_queue.delete(delete_queue.ready_at(start + grace - Duration::from_nanos(1)));
        assert!(is_registered(&delete_queue, first));
        delete_queue.delete(delete_queue.ready_at(start + grace));
        assert!(!is_registered(&delete_queue, first));
        assert!(is_registered(&delete_queue, second));
        delete_queue.delete(delete_queue.ready_at(later + grace));
        assert!(!is_registered(&delete_queue, second));
    }

    /// Scenario: with a grace period of 30 seconds, an entity is queued before an exporter
    /// attaches. Sweeps run while the exporter is attached and after it detached, and
    /// nothing else is queued.
    /// Guarantees: a sweep deletes nothing while an exporter is attached. Without one, the
    /// entity stays until its grace period is over, and the next sweep deletes it.
    #[test]
    fn sweep_deletes_after_the_grace_period_without_an_exporter() {
        let grace = Duration::from_secs(30);
        let (delete_queue, engine) = delete_queue(grace);
        let key = register(&delete_queue, engine);
        let start = Instant::now();
        delete_queue.push_with(key, || start);
        assert!(is_registered(&delete_queue, key));

        let exporter = delete_queue.attach_exporter();
        delete_queue.sweep_at(start + grace);
        assert!(is_registered(&delete_queue, key));
        drop(exporter);

        delete_queue.sweep_at(start + grace - Duration::from_nanos(1));
        assert!(is_registered(&delete_queue, key));
        delete_queue.sweep_at(start + grace);
        assert!(!is_registered(&delete_queue, key));
    }

    /// Scenario: an exporter detaches while the grace period of one entity is over and that
    /// of another one is not. What was ready for it is deleted after another exporter
    /// attached.
    /// Guarantees: detaching deletes only the first entity, and a stale result of `ready`
    /// does not delete what was queued later.
    #[test]
    fn detaching_deletes_only_expired_entities() {
        let grace = Duration::from_millis(1);
        let (delete_queue, engine) = delete_queue(grace);
        let exporter = delete_queue.attach_exporter();
        let [expired, recent] = [(); 2].map(|()| register(&delete_queue, engine));
        delete_queue.push(expired);
        std::thread::sleep(grace);
        let stale = delete_queue.ready();
        // Far in the future, so that it does not matter how long the test takes.
        delete_queue.push_with(recent, || Instant::now() + Duration::from_secs(3600));

        drop(exporter);
        assert!(!is_registered(&delete_queue, expired));
        assert!(is_registered(&delete_queue, recent));

        let _exporter = delete_queue.attach_exporter();
        delete_queue.delete(stale);
        assert!(is_registered(&delete_queue, recent));
    }

    /// Scenario: an entity is queued without a grace period and without an exporter.
    /// Guarantees: it is deleted right away.
    #[test]
    fn deletes_directly_without_a_grace_period_and_exporter() {
        let (delete_queue, engine) = delete_queue(Duration::ZERO);
        let key = register(&delete_queue, engine);
        delete_queue.push(key);
        assert!(!is_registered(&delete_queue, key));
    }

    /// Scenario: an owner that holds the last reference to its parent is dropped.
    /// Guarantees: it is queued before its parent, so that a part never outlives what it
    /// is part of, nor goes in a later step.
    #[test]
    fn owners_are_queued_before_their_parents() {
        let (delete_queue, engine) = delete_queue(Duration::ZERO);
        let _exporter = delete_queue.attach_exporter();
        let (pipeline, expected) = register_pipeline(&delete_queue, engine);

        drop(pipeline);

        let state = delete_queue.state.lock();
        let queue: Vec<_> = state.queue.iter().map(|entity| entity.root).collect();
        assert_eq!(queue, expected);
    }

    /// Scenario: a full queue with a long grace period gets one more entity at a time
    /// while an export is blocked. The oldest ones are a pipeline and its group. Then the
    /// blocked export deletes what was ready for it.
    /// Guarantees: each push deletes only the oldest entity, within its grace period and a
    /// part before its parent. The rest stays, also for an export that started before.
    #[test]
    fn full_queue_deletes_the_oldest_first() {
        let grace = Duration::from_secs(3600);
        let (delete_queue, engine) = delete_queue_with_limit(grace, 2);
        let _exporter = delete_queue.attach_exporter();
        let (pipeline, [pipeline_key, group_key]) = register_pipeline(&delete_queue, engine);
        let registered = |keys: &[EntityKey]| -> Vec<bool> {
            keys.iter()
                .map(|key| is_registered(&delete_queue, *key))
                .collect()
        };

        drop(pipeline);
        let blocked = delete_queue.ready_at(Instant::now() + 2 * grace);
        assert_eq!(registered(&[pipeline_key, group_key]), [true, true]);

        let first = register(&delete_queue, engine);
        delete_queue.push(first);
        assert_eq!(
            registered(&[pipeline_key, group_key, first]),
            [false, true, true]
        );

        let second = register(&delete_queue, engine);
        delete_queue.push(second);
        assert_eq!(registered(&[group_key, first, second]), [false, true, true]);

        delete_queue.delete(blocked);
        assert_eq!(registered(&[first, second, engine]), [true, true, true]);
    }

    /// Scenario: a full queue gets two more entities, an export empties it, and then it is
    /// filled again until it is over the limit once.
    /// Guarantees: each time, one warning reports that the queue became full, and one
    /// reports the number of entities deleted early when it is no longer full.
    #[test]
    fn full_queue_warns_once_and_reports_the_total() {
        let (delete_queue, engine) = delete_queue_with_limit(Duration::ZERO, 2);
        let _exporter = delete_queue.attach_exporter();
        let warnings = |event, field, f: &dyn Fn()| capture_events(event, Level::WARN, field, f).1;
        let fill = |count| {
            for _ in 0..count {
                delete_queue.push(register(&delete_queue, engine));
            }
        };
        let export = || delete_queue.delete(delete_queue.ready());
        let [full, recovered] = ["entity_delete_queue.full", "entity_delete_queue.recovered"];

        assert!(warnings(full, "limit", &|| fill(2)).is_empty());
        assert_eq!(warnings(full, "limit", &|| fill(2)), ["2"]);
        assert_eq!(warnings(recovered, "deleted", &export), ["2"]);
        assert!(warnings(recovered, "deleted", &export).is_empty());
        assert_eq!(warnings(full, "limit", &|| fill(3)), ["2"]);
        assert_eq!(warnings(recovered, "deleted", &export), ["1"]);
    }
}
