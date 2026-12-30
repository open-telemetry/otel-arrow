// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The telemetry registry component combining entity and metrics registries (see the ITS diagram
//! architecture in the main [README.md](../README.md) file of this crate.

use crate::attributes::{AttributeSetHandler, CapturedAttributes, MeasurementAttributeSet};
use crate::descriptor::{MeasurementAttributeDescriptor, MetricsDescriptor};
use crate::entity::{
    Entity, EntityRecord, EntityRegistry, NewEntity, RegisterOutcome, ScopeAttribute, Uid,
    report_rejections,
};
use crate::metrics::{
    MeasurementMetricSet, MeasurementMetricSetHandler, MetricExportBatch, MetricExportCheckpoint,
    MetricSet, MetricSetHandler, MetricSetRegistry, MetricSetUnregister, MetricValue,
    MetricsIterator, RegistrationMetricSetHandler,
    report_rejections as report_metric_set_rejections,
};
use crate::otel_debug;
use crate::reporter::MetricsFlushHandle;
use crate::semconv::SemConvRegistry;
use parking_lot::Mutex;
use slotmap::{Key, new_key_type};
use std::fmt::Debug;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

new_key_type! {
    /// This key is used to identify a specific entity entry in the entity registry (slotmap index).
    pub(crate) struct EntitySlot;

    /// This key is used to identify a specific metrics entry in the metric set registry (slotmap
    /// index).
    pub struct MetricSetKey;
}

/// A `Copy` handle to a registered entity: its place in the registry and its uid.
///
/// A handle does not keep the entity registered. It stops resolving once the entity
/// is removed, and never resolves to another entity in the same registry. A handle to
/// a typed entity does not resolve in another registry either. Handles of untyped
/// entities have a nil uid, so another registry cannot tell them apart from its own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EntityKey {
    slot: EntitySlot,
    uid: Uid,
}

impl EntityKey {
    pub(crate) const fn new(slot: EntitySlot, uid: Uid) -> Self {
        Self { slot, uid }
    }

    pub(crate) const fn slot(self) -> EntitySlot {
        self.slot
    }

    /// Returns the uid of a typed entity.
    ///
    /// Entities registered from a de-duplicated attribute set have no uid of their
    /// own and return the nil UUID.
    #[must_use]
    pub const fn uid(self) -> Uid {
        self.uid
    }

    /// Returns false for an entity registered from a de-duplicated attribute set.
    pub(crate) fn is_typed(self) -> bool {
        self.uid != Uid::NIL
    }

    /// Returns the registry index and version as one integer, which is unique among
    /// the entities of one registry.
    pub(crate) fn as_u64(self) -> u64 {
        self.slot.data().as_ffi()
    }
}

/// A null handle, which never resolves to an entity.
impl Default for EntityKey {
    fn default() -> Self {
        Self::new(EntitySlot::default(), Uid::NIL)
    }
}

/// Hashes only the slot, which already identifies the entity within a registry.
impl Hash for EntityKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.slot.hash(state);
    }
}

/// Prints the slot only, e.g. `EntityKey(1v3)`. Console logs contain this text when an
/// entity cannot be looked up.
impl Debug for EntityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("EntityKey").field(&self.slot.data()).finish()
    }
}

/// A sendable and cloneable handle on a telemetry registry.
///
/// # Performance Note
///
/// The mutexes used here ARE NOT on the hot path of metrics reporting. They are only used:
/// - when registering new metrics (which is a rare operation compared to reporting metrics),
/// - or when the consumer of the MPSC channel aggregates the received metrics into the registry
///   (which is not on the hot path either).
#[derive(Debug, Clone)]
pub struct TelemetryRegistryHandle {
    pub(crate) registry: Arc<Mutex<TelemetryRegistry>>,
    metrics_flusher: Arc<Mutex<Option<MetricsFlushHandle>>>,
    /// Wakes the metrics collector when the first grace deadline is queued.
    unregister_notify: Arc<Notify>,
}

/// An owned metrics export that is committed only after downstream delivery.
///
/// Dropping this value without calling [`Self::commit`] restores resettable
/// values to the registry, merging them with values accumulated while the
/// export was in flight. Current-value instruments retain their newest value
/// and are marked dirty so the next export retries them.
#[derive(Debug)]
#[must_use = "an uncommitted metrics export is rolled back when dropped"]
pub struct MetricExportTransaction {
    registry: TelemetryRegistryHandle,
    /// Kept in an `Option` so commit can take ownership and disarm [`Drop`].
    batch: Option<MetricExportBatch>,
    /// Parallel to `batch.metric_sets`; maps owned values back to registry entries.
    checkpoints: Vec<MetricExportCheckpoint>,
}

impl MetricExportTransaction {
    /// Returns the owned batch to encode and deliver.
    #[must_use]
    pub fn batch(&self) -> &MetricExportBatch {
        self.batch.as_ref().expect("export transaction has a batch")
    }

    /// Commits successful delivery and returns the exported batch.
    #[must_use]
    pub fn commit(mut self) -> MetricExportBatch {
        {
            let mut reg = self.registry.registry.lock();
            let TelemetryRegistry {
                entities, metrics, ..
            } = &mut *reg;
            metrics.commit_export_batch(entities, &self.checkpoints);
        }
        self.checkpoints.clear();
        self.batch.take().expect("export transaction has a batch")
    }
}

impl Drop for MetricExportTransaction {
    fn drop(&mut self) {
        if let Some(batch) = &self.batch {
            self.registry
                .registry
                .lock()
                .metrics
                .rollback_export_batch(batch, &self.checkpoints);
        }
    }
}

/// The main telemetry registry maintaining both entity and metric set registries.
#[derive(Debug, Default)]
pub(crate) struct TelemetryRegistry {
    pub(crate) entities: EntityRegistry,
    pub(crate) metrics: MetricSetRegistry,
}

impl Default for TelemetryRegistryHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryRegistryHandle {
    /// Creates a new `TelemetryRegistryHandle` with grace retention disabled.
    #[must_use]
    pub fn new() -> Self {
        Self::with_unregister_grace(Duration::ZERO)
    }

    /// Creates a new `TelemetryRegistryHandle` with a fixed unregister grace
    /// period.
    ///
    /// During the grace period an unregistered metric set keeps its entity and
    /// final values, still accepts late snapshots, and is still reported by
    /// scrapes. This gives a scraper time to observe the final values of
    /// components that shut down. `Duration::ZERO` removes metric sets as soon as
    /// any pending export completes.
    ///
    /// The grace period is fixed for the life of the registry so that queued
    /// grace deadlines stay ordered and the collector can pick its collection
    /// loop once at startup.
    #[must_use]
    pub fn with_unregister_grace(grace: Duration) -> Self {
        Self {
            registry: Arc::new(Mutex::new(TelemetryRegistry {
                metrics: MetricSetRegistry::with_unregister_grace(grace),
                ..Default::default()
            })),
            metrics_flusher: Arc::new(Mutex::new(None)),
            unregister_notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn configure_metrics_collector(&self, flusher: MetricsFlushHandle) {
        *self.metrics_flusher.lock() = Some(flusher);
        self.registry.lock().metrics.set_has_metric_exporter();
    }

    /// Flushes snapshots accepted by the internal metrics collector, if one is configured.
    pub async fn flush_pending_metrics(&self) -> Result<(), crate::error::Error> {
        let flusher = self.metrics_flusher.lock().clone();
        match flusher {
            Some(flusher) => flusher.flush().await,
            None => Ok(()),
        }
    }

    /// Registers (or reuses) an entity for the provided attribute set.
    /// Logs the entity definition when a new entity is created.
    pub fn register_entity(
        &self,
        attrs: impl AttributeSetHandler + Send + Sync + 'static,
    ) -> EntityKey {
        let schema = attrs.schema_name();
        let definition = attrs.attributes_to_string();
        let outcome = self.registry.lock().entities.register(attrs);
        if let RegisterOutcome::Created(_) = outcome {
            // Log the entity definition.
            //
            // TODO(#1907): This could benefit from logging a human-readable form
            // of the entity that we refer to later in the logs, instead of logging
            // every key/value in every line of console_async output.
            otel_debug!("registry.define_entity", schema, definition);
        }
        outcome.key()
    }

    /// Registers a new typed entity and returns its handle.
    ///
    /// Every call creates a distinct entity with a fresh uid, whatever its
    /// attributes. The caller owns the entity and releases it with
    /// [`Self::unregister_entity`]. The entity stays registered while metric sets or
    /// other entities still refer to it.
    ///
    /// `extra_scope` adds scope attributes to this entity only. Entities related to
    /// it do not inherit them.
    ///
    /// The registry lock is held while the targets are looked up and their
    /// attributes are copied into the scope of the new entity. The uid and the
    /// attribute values are created before that, and logging happens after it.
    ///
    /// # Panics
    ///
    /// With debug assertions, panics if a relationship target is not registered or
    /// has an undeclared type, if the scope would describe two entities of one type,
    /// or if an `extra_scope` key repeats another scope attribute. Without them, an
    /// error is logged and the entity is registered without the offending part. A
    /// target with an undeclared type is kept, because it exists.
    pub fn register_typed_entity<E: Entity>(
        &self,
        entity: E,
        extra_scope: &[ScopeAttribute],
    ) -> EntityKey {
        self.register_typed_entity_with(entity, extra_scope, cfg!(debug_assertions))
    }

    /// Registers a typed entity. An invalid registration panics if `strict`, and is
    /// logged otherwise. Tests use this to cover the behavior of release builds.
    pub(crate) fn register_typed_entity_with<E: Entity>(
        &self,
        entity: E,
        extra_scope: &[ScopeAttribute],
        strict: bool,
    ) -> EntityKey {
        let entity = NewEntity::new(&entity, extra_scope);
        let registered = self.registry.lock().entities.register_typed(entity);
        if strict && !registered.rejections.is_empty() {
            // The caller never receives the key, so nothing else could release it.
            let _ = self.unregister_entity(registered.key);
        }
        report_rejections(E::TYPE, registered.key, &registered.rejections, strict);
        otel_debug!(
            "registry.define_entity",
            schema = E::TYPE,
            uid = %registered.key.uid(),
            definition = registered.scope.attributes_to_string()
        );
        registered.key
    }

    /// Returns the type, attributes and relationships of a registered typed entity.
    ///
    /// The registry lock is held for one lookup.
    #[must_use]
    pub fn typed_entity(&self, entity_key: EntityKey) -> Option<Arc<EntityRecord>> {
        self.registry.lock().entities.typed_record(entity_key)
    }

    /// Returns every registered typed entity, in no particular order.
    ///
    /// The result is consistent: the target of every relationship is in it too. The
    /// registry lock is held while one pointer per entity is copied.
    #[must_use]
    pub fn typed_entities(&self) -> Vec<Arc<EntityRecord>> {
        self.registry.lock().entities.typed_records()
    }

    /// Releases the caller's ownership of an entity. Returns true if this call
    /// released a reference.
    ///
    /// The entity is removed when its last reference is released, which releases its
    /// relationship targets in turn. The registry lock is held during that, for a time
    /// proportional to the number of entities removed and their relationships.
    ///
    /// Repeated calls for a typed entity do nothing. An entity from
    /// [`Self::register_entity`] is released once per registration instead.
    #[must_use]
    pub fn unregister_entity(&self, entity_key: EntityKey) -> bool {
        self.registry.lock().entities.unregister(entity_key)
    }

    /// Returns the total number of registered entities.
    #[must_use]
    pub fn entity_count(&self) -> usize {
        self.registry.lock().entities.len()
    }

    /// Visits a single entity by key.
    pub fn visit_entity<F, T>(&self, key: EntityKey, f: F) -> Option<T>
    where
        F: FnOnce(&dyn AttributeSetHandler) -> T,
    {
        let reg = self.registry.lock();
        reg.entities.get(key).map(|attrs| f(attrs))
    }

    fn register_metric_set_for_new_entity<A, R>(
        &self,
        scope_attrs: A,
        register: impl FnOnce(&mut MetricSetRegistry, EntityKey) -> R,
    ) -> R
    where
        A: AttributeSetHandler + Send + Sync + 'static,
    {
        let mut registry = self.registry.lock();
        let entity_key = registry.entities.register(scope_attrs).key();
        register(&mut registry.metrics, entity_key)
    }

    /// Registers a metric set on an entity after checking it. An invalid registration
    /// panics if `strict`, before anything is registered, and is logged otherwise.
    fn register_metric_set_for_existing_entity<R>(
        &self,
        entity_key: EntityKey,
        descriptor: &'static MetricsDescriptor,
        measurement_attributes: &'static [MeasurementAttributeDescriptor],
        CapturedAttributes(registration_attributes): CapturedAttributes,
        strict: bool,
        register: impl FnOnce(&mut MetricSetRegistry, EntityKey, Vec<(String, String)>) -> R,
    ) -> R {
        let mut registry = self.registry.lock();
        let rejections = registry.metrics.check_registration(
            &registry.entities,
            entity_key,
            descriptor,
            measurement_attributes,
            &registration_attributes,
        );
        let registered = if strict && !rejections.is_empty() {
            None
        } else {
            let retained = registry.entities.retain(entity_key);
            debug_assert!(retained, "entity key must be registered before metrics");
            Some(register(
                &mut registry.metrics,
                entity_key,
                registration_attributes,
            ))
        };
        drop(registry);
        report_metric_set_rejections(descriptor.name, entity_key, &rejections, strict);
        registered.expect("reporting panics when the metric set is not registered")
    }

    /// Registers a metric set on an entity, with registration attributes that may come
    /// from several attribute sets. Used by registrars.
    ///
    /// The registry lock is held while the metric set is compared with the scope and
    /// the other metric sets of a typed entity. Logging happens after it.
    ///
    /// # Panics
    ///
    /// With debug assertions, panics if the entity is typed and a data point attribute
    /// key has more than one source or repeats a scope attribute, or if the entity
    /// already has a metric with the same full name and registration attributes.
    /// Without them, an error is logged and the metric set is registered unchanged.
    #[must_use]
    #[doc(hidden)]
    pub fn register_metric_set_with_captured_attributes<
        M: MetricSetHandler + Default + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        attributes: CapturedAttributes,
    ) -> MetricSet<M> {
        self.register_metric_set_with(entity_key, attributes, cfg!(debug_assertions))
    }

    /// Tests use this to cover the behavior of release builds.
    pub(crate) fn register_metric_set_with<M: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
        entity_key: EntityKey,
        attributes: CapturedAttributes,
        strict: bool,
    ) -> MetricSet<M> {
        self.register_metric_set_for_existing_entity(
            entity_key,
            M::default().descriptor(),
            &[],
            attributes,
            strict,
            MetricSetRegistry::register_with_registration_attributes::<M>,
        )
    }

    /// Like [`Self::register_metric_set_with_captured_attributes`], for a metric set
    /// with measurement attributes.
    #[must_use]
    #[doc(hidden)]
    pub fn register_measurement_metric_set_with_captured_attributes<
        M: MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        attributes: CapturedAttributes,
    ) -> MeasurementMetricSet<M> {
        self.register_measurement_metric_set_with(entity_key, attributes, cfg!(debug_assertions))
    }

    /// Tests use this to cover the behavior of release builds.
    pub(crate) fn register_measurement_metric_set_with<
        M: MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        attributes: CapturedAttributes,
        strict: bool,
    ) -> MeasurementMetricSet<M> {
        self.register_metric_set_for_existing_entity(
            entity_key,
            M::default().descriptor(),
            M::MeasurementAttributes::DESCRIPTORS,
            attributes,
            strict,
            MetricSetRegistry::register_with_registration_and_measurement_attributes::<M>,
        )
    }

    /// Registers a metric set type with the given scope attributes and returns a `MetricSet`
    /// instance that can be used to report metrics for that type.
    pub fn register_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
        attrs: impl AttributeSetHandler + Send + Sync + 'static,
    ) -> MetricSet<T> {
        // TODO: Note this code path is not logged the way entity registration
        // does for referring to in console logs. Will be needed to print metrics
        // to the console.
        self.register_metric_set_for_new_entity(attrs, MetricSetRegistry::register::<T>)
    }

    /// Registers a metric set type for an existing entity key.
    #[must_use]
    pub fn register_metric_set_for_entity<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
        entity_key: EntityKey,
    ) -> MetricSet<T> {
        self.register_metric_set_with_captured_attributes(entity_key, CapturedAttributes::new())
    }

    /// Internal registrar operation for registration-time item attributes.
    ///
    /// This is public only so engine contexts and generated metric-set `register(...)`
    /// methods (e.g. `MyMetrics::register`) can select an entity scope. Component code
    /// must use the generated `MyMetrics::register(...)` method.
    #[doc(hidden)]
    pub fn register_metric_set_with_registration_attributes<
        M: RegistrationMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        scope_attrs: impl AttributeSetHandler + Send + Sync + 'static,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MetricSet<M> {
        let CapturedAttributes(registration_attributes) =
            CapturedAttributes::new().with(registration_attrs);
        self.register_metric_set_for_new_entity(scope_attrs, |metrics, entity_key| {
            metrics.register_with_registration_attributes(entity_key, registration_attributes)
        })
    }

    /// Internal registrar operation for an existing entity key.
    #[must_use]
    #[doc(hidden)]
    pub fn register_metric_set_with_registration_attributes_for_entity<
        M: RegistrationMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MetricSet<M> {
        self.register_metric_set_with_captured_attributes(
            entity_key,
            CapturedAttributes::new().with(registration_attrs),
        )
    }

    /// Internal registrar operation for a measurement metric set.
    #[doc(hidden)]
    pub fn register_metric_set_with_measurement_attributes<
        M: MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        scope_attrs: impl AttributeSetHandler + Send + Sync + 'static,
    ) -> MeasurementMetricSet<M> {
        self.register_metric_set_for_new_entity(scope_attrs, |metrics, entity_key| {
            metrics.register_with_measurement_attributes::<M>(entity_key)
        })
    }

    /// Internal registrar operation for a measurement metric set on an existing entity.
    #[must_use]
    #[doc(hidden)]
    pub fn register_metric_set_with_measurement_attributes_for_entity<
        M: MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
    ) -> MeasurementMetricSet<M> {
        self.register_measurement_metric_set_with_captured_attributes(
            entity_key,
            CapturedAttributes::new(),
        )
    }

    /// Internal registrar operation for registration and measurement attributes.
    #[must_use]
    #[doc(hidden)]
    pub fn register_metric_set_with_registration_and_measurement_attributes<
        M: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        scope_attrs: impl AttributeSetHandler + Send + Sync + 'static,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MeasurementMetricSet<M> {
        let CapturedAttributes(registration_attributes) =
            CapturedAttributes::new().with(registration_attrs);
        self.register_metric_set_for_new_entity(scope_attrs, |metrics, entity_key| {
            metrics.register_with_registration_and_measurement_attributes::<M>(
                entity_key,
                registration_attributes,
            )
        })
    }

    /// Internal registrar operation for combined attributes on an existing entity.
    #[must_use]
    #[doc(hidden)]
    pub fn register_metric_set_with_registration_and_measurement_attributes_for_entity<
        M: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MeasurementMetricSet<M> {
        self.register_measurement_metric_set_with_captured_attributes(
            entity_key,
            CapturedAttributes::new().with(registration_attrs),
        )
    }

    /// Returns the configured unregister grace period (`Duration::ZERO` when
    /// grace retention is disabled).
    pub(crate) fn metric_unregister_grace(&self) -> Duration {
        self.registry.lock().metrics.unregister_grace()
    }

    /// Unregisters a metric set by key.
    #[must_use]
    pub fn unregister_metric_set(&self, metrics_key: MetricSetKey) -> bool {
        self.unregister_metric_set_with(metrics_key, Instant::now)
    }

    /// Unregisters a metric set using an explicit unregistration time.
    ///
    /// Test-only: production callers use [`Self::unregister_metric_set`],
    /// which samples the time under the registry lock. Tests pass a fixed
    /// time for determinism.
    #[cfg(test)]
    pub(crate) fn unregister_metric_set_at(&self, metrics_key: MetricSetKey, now: Instant) -> bool {
        self.unregister_metric_set_with(metrics_key, || now)
    }

    /// Unregisters a metric set, reading the unregistration time from `now`
    /// while holding the registry lock. Sampling under the lock keeps grace
    /// deadlines queued in order when several threads unregister concurrently.
    fn unregister_metric_set_with(
        &self,
        metrics_key: MetricSetKey,
        now: impl FnOnce() -> Instant,
    ) -> bool {
        let (found, first_deadline_queued) = {
            let mut reg = self.registry.lock();
            let TelemetryRegistry {
                entities, metrics, ..
            } = &mut *reg;
            let had_deadline = metrics.next_unregister_deadline().is_some();
            let found = match metrics.unregister(metrics_key, now()) {
                Some(MetricSetUnregister::Removed(entity_key)) => {
                    let _ = entities.release(entity_key);
                    true
                }
                Some(MetricSetUnregister::Deferred) => true,
                None => false,
            };
            (
                found,
                !had_deadline && metrics.next_unregister_deadline().is_some(),
            )
        };
        // Deadlines are queued in order, so only the first one can move the
        // collector's next wakeup earlier. Notify outside the registry lock.
        if first_deadline_queued {
            self.unregister_notify.notify_one();
        }
        found
    }

    /// Notified when a grace deadline is queued while none was pending.
    pub(crate) fn unregister_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.unregister_notify)
    }

    /// Returns the earliest queued unregister grace deadline, if any.
    pub(crate) fn next_metric_unregister_deadline(&self) -> Option<Instant> {
        self.registry.lock().metrics.next_unregister_deadline()
    }

    /// Removes metric sets whose grace deadline is at or before `now` and
    /// returns the next queued deadline.
    pub(crate) fn reap_expired_metric_unregisters(&self, now: Instant) -> Option<Instant> {
        let mut reg = self.registry.lock();
        let TelemetryRegistry {
            entities, metrics, ..
        } = &mut *reg;
        metrics.reap_expired_unregisters(entities, now)
    }

    /// Adds a new metrics snapshot to the aggregator for the given key and bucket.
    pub fn accumulate_metric_set_snapshot(
        &self,
        metric_set_key: MetricSetKey,
        bucket: usize,
        metrics: &[MetricValue],
    ) {
        self.registry
            .lock()
            .metrics
            .accumulate_snapshot(metric_set_key, bucket, metrics);
    }

    /// Returns the total number of registered metric sets.
    #[must_use]
    pub fn metric_set_count(&self) -> usize {
        self.registry.lock().metrics.len()
    }

    /// Visits metric sets, yields a zero-alloc iterator
    /// of (MetricsField, value), then resets the values to zero.
    pub fn visit_metrics_and_reset<F>(&self, f: F)
    where
        for<'a> F:
            FnMut(&'static MetricsDescriptor, &'a dyn AttributeSetHandler, MetricsIterator<'a>),
    {
        self.visit_metrics_and_reset_with_zeroes(f, false);
    }

    /// Visits metric sets, yields a zero-alloc iterator
    /// of (MetricsField, value), then resets the values to zero.
    /// Retains zero-valued metrics if `keep_all_zeroes` is true.
    pub fn visit_metrics_and_reset_with_zeroes<F>(&self, mut f: F, keep_all_zeroes: bool)
    where
        for<'a> F:
            FnMut(&'static MetricsDescriptor, &'a dyn AttributeSetHandler, MetricsIterator<'a>),
    {
        self.visit_metrics_and_reset_with_item_attrs(
            |desc, attrs, _dp, iter| f(desc, attrs, iter),
            keep_all_zeroes,
        );
    }

    /// Visits every non-empty item bucket, yielding the per-item
    /// enum/registration attributes (`&[(key, value)]`) in addition to scope attributes,
    /// then resets the visited bucket to zero.
    ///
    /// The item attributes are empty for plain metric sets; the primary
    /// consumer is the OTLP metrics bridge, which attaches them to the emitted
    /// OpenTelemetry data points.
    pub fn visit_metrics_and_reset_with_item_attrs<F>(&self, f: F, keep_all_zeroes: bool)
    where
        for<'a> F: FnMut(
            &'static MetricsDescriptor,
            &'a dyn AttributeSetHandler,
            &'a [(&'a str, &'a str)],
            MetricsIterator<'a>,
        ),
    {
        let mut reg = self.registry.lock();
        let TelemetryRegistry {
            entities, metrics, ..
        } = &mut *reg;
        metrics.visit_and_reset_with_item_attrs(entities, f, keep_all_zeroes);
    }

    /// Atomically drains the pending metrics export accumulator into an owned batch.
    ///
    /// Encoding and downstream waits can safely happen after this method returns;
    /// neither holds the registry mutex.
    #[must_use]
    pub fn drain_metric_export_batch(&self) -> MetricExportBatch {
        self.begin_metric_export_batch().commit()
    }

    #[cfg(test)]
    pub(crate) fn drain_metric_export_batch_at(&self, time_unix_nano: u64) -> MetricExportBatch {
        self.begin_metric_export_batch_at(time_unix_nano).commit()
    }

    /// Starts an export transaction that rolls back unless delivery is committed.
    ///
    /// Encoding and downstream delivery happen without holding the registry
    /// lock. Call [`MetricExportTransaction::commit`] only after delivery has
    /// succeeded; errors and future cancellation safely trigger rollback.
    pub fn begin_metric_export_batch(&self) -> MetricExportTransaction {
        self.begin_metric_export_batch_at(crate::metrics::unix_time_nanos())
    }

    /// Starts a transaction using an explicit collection time.
    ///
    /// The explicit timestamp keeps registry tests deterministic; production
    /// callers use [`Self::begin_metric_export_batch`].
    pub(crate) fn begin_metric_export_batch_at(
        &self,
        time_unix_nano: u64,
    ) -> MetricExportTransaction {
        let mut reg = self.registry.lock();
        let TelemetryRegistry {
            entities, metrics, ..
        } = &mut *reg;
        let (batch, checkpoints) = metrics.begin_export_batch(entities, time_unix_nano);
        MetricExportTransaction {
            registry: self.clone(),
            batch: Some(batch),
            checkpoints,
        }
    }

    /// Visits the admin metrics accumulator, then resets only that accumulator.
    ///
    /// This does not consume data pending for ITS export.
    pub fn visit_admin_metrics_and_reset<F>(&self, f: F)
    where
        for<'a> F:
            FnMut(&'static MetricsDescriptor, &'a dyn AttributeSetHandler, MetricsIterator<'a>),
    {
        self.visit_admin_metrics_and_reset_with_zeroes(f, false);
    }

    /// Visits the admin metrics accumulator under a single registry lock and
    /// resets only that accumulator if every visitor call succeeds.
    ///
    /// If `f` returns an error, visiting stops immediately and no admin buckets
    /// are reset. This does not consume data pending for ITS export.
    pub fn try_visit_admin_metrics_and_reset<F, E>(&self, mut f: F) -> Result<(), E>
    where
        for<'a> F: FnMut(
            &'static MetricsDescriptor,
            &'a dyn AttributeSetHandler,
            MetricsIterator<'a>,
        ) -> Result<(), E>,
    {
        self.try_collect_admin_metrics_and_reset(
            (),
            |(), desc, attrs, iter| f(desc, attrs, iter),
            |()| Ok(()),
        )
    }

    /// Visits the admin metrics accumulator into `state` under a single
    /// registry lock, runs `finalize` on the collected state, and resets only
    /// that accumulator if both visiting and `finalize` succeed.
    ///
    /// If either `visit` or `finalize` returns an error, no admin buckets are
    /// reset. This does not consume data pending for ITS export.
    pub fn try_collect_admin_metrics_and_reset<S, T, E, F, C>(
        &self,
        state: S,
        mut visit: F,
        finalize: C,
    ) -> Result<T, E>
    where
        for<'a> F: FnMut(
            &mut S,
            &'static MetricsDescriptor,
            &'a dyn AttributeSetHandler,
            MetricsIterator<'a>,
        ) -> Result<(), E>,
        C: FnOnce(S) -> Result<T, E>,
    {
        let mut reg = self.registry.lock();
        let TelemetryRegistry {
            entities, metrics, ..
        } = &mut *reg;
        metrics.try_collect_admin_metrics_and_reset(
            entities,
            state,
            |acc, desc, attrs, _item, iter| visit(acc, desc, attrs, iter),
            finalize,
            false,
        )
    }

    /// Visits and resets the admin accumulator, optionally retaining zero-valued sets.
    pub fn visit_admin_metrics_and_reset_with_zeroes<F>(&self, mut f: F, keep_all_zeroes: bool)
    where
        for<'a> F:
            FnMut(&'static MetricsDescriptor, &'a dyn AttributeSetHandler, MetricsIterator<'a>),
    {
        self.visit_admin_metrics_and_reset_with_item_attrs(
            |desc, attrs, _item, iter| f(desc, attrs, iter),
            keep_all_zeroes,
        );
    }

    /// Visits and resets the admin accumulator with per-item attributes.
    pub fn visit_admin_metrics_and_reset_with_item_attrs<F>(&self, f: F, keep_all_zeroes: bool)
    where
        for<'a> F: FnMut(
            &'static MetricsDescriptor,
            &'a dyn AttributeSetHandler,
            &'a [(&'a str, &'a str)],
            MetricsIterator<'a>,
        ),
    {
        let mut reg = self.registry.lock();
        let TelemetryRegistry {
            entities, metrics, ..
        } = &mut *reg;
        metrics.visit_admin_metrics_and_reset(entities, f, keep_all_zeroes);
    }

    /// Generates a SemConvRegistry from the current MetricSetRegistry.
    /// AttributeFields are deduplicated based on their key.
    #[must_use]
    pub fn generate_semconv_registry(&self) -> SemConvRegistry {
        let reg = self.registry.lock();
        reg.metrics.generate_semconv_registry(&reg.entities)
    }

    /// Visits current metric sets without resetting them.
    /// This is useful for read-only access to metrics for HTTP endpoints.
    pub fn visit_current_metrics<F>(&self, f: F)
    where
        for<'a> F:
            FnMut(&'static MetricsDescriptor, &'a dyn AttributeSetHandler, MetricsIterator<'a>),
    {
        self.visit_current_metrics_with_zeroes(f, false);
    }

    /// Fallible variant of [`Self::visit_current_metrics`] that stops on the
    /// first visitor error without resetting any buckets.
    pub fn try_visit_current_metrics<F, E>(&self, mut f: F) -> Result<(), E>
    where
        for<'a> F: FnMut(
            &'static MetricsDescriptor,
            &'a dyn AttributeSetHandler,
            MetricsIterator<'a>,
        ) -> Result<(), E>,
    {
        let reg = self.registry.lock();
        reg.metrics.try_visit_current_with_item_attrs(
            &reg.entities,
            |desc, attrs, _dp, iter| f(desc, attrs, iter),
            false,
        )
    }

    /// Visits current metric sets without resetting them, with optional zero retention.
    /// This is useful for read-only access to metrics for HTTP endpoints.
    pub fn visit_current_metrics_with_zeroes<F>(&self, mut f: F, keep_all_zeroes: bool)
    where
        for<'a> F:
            FnMut(&'static MetricsDescriptor, &'a dyn AttributeSetHandler, MetricsIterator<'a>),
    {
        self.visit_current_metrics_with_item_attrs(
            |desc, attrs, _dp, iter| f(desc, attrs, iter),
            keep_all_zeroes,
        );
    }

    /// Read-only variant of [`Self::visit_metrics_and_reset_with_item_attrs`]
    /// that does not reset bucket values.
    pub fn visit_current_metrics_with_item_attrs<F>(&self, f: F, keep_all_zeroes: bool)
    where
        for<'a> F: FnMut(
            &'static MetricsDescriptor,
            &'a dyn AttributeSetHandler,
            &'a [(&'a str, &'a str)],
            MetricsIterator<'a>,
        ),
    {
        let reg = self.registry.lock();
        reg.metrics
            .visit_current_with_item_attrs(&reg.entities, f, keep_all_zeroes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{
        AttributeSetHandler, AttributeSetKeySchema, AttributeValue, MeasurementAttributeSet,
    };
    use crate::descriptor::{
        AttributeField, AttributeValueType, AttributesDescriptor, Instrument,
        MeasurementAttributeDescriptor, MetricValueType, MetricsField, Temporality,
    };
    use std::fmt::Debug;

    // Mock implementations for testing
    #[derive(Debug)]
    struct MockMetricSet {
        values: Vec<MetricValue>,
    }

    impl MockMetricSet {
        fn new() -> Self {
            Self {
                values: vec![MetricValue::from(0u64), MetricValue::from(0u64)],
            }
        }
    }

    impl Default for MockMetricSet {
        fn default() -> Self {
            Self::new()
        }
    }

    static MOCK_METRICS_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test_metrics",
        metrics: &[
            MetricsField {
                name: "counter1",
                unit: "1",
                brief: "Test counter 1",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                value_type: MetricValueType::U64,
            },
            MetricsField {
                name: "counter2",
                unit: "1",
                brief: "Test counter 2",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                value_type: MetricValueType::U64,
            },
        ],
    };

    static MOCK_ATTRIBUTES_DESCRIPTOR: AttributesDescriptor = AttributesDescriptor {
        name: "test_attributes",
        fields: &[AttributeField {
            key: "test_key",
            r#type: AttributeValueType::String,
            brief: "Test attribute",
        }],
    };

    impl MetricSetHandler for MockMetricSet {
        fn descriptor(&self) -> &'static MetricsDescriptor {
            &MOCK_METRICS_DESCRIPTOR
        }

        fn snapshot_values(&self) -> Vec<MetricValue> {
            self.values.clone()
        }

        fn clear_values(&mut self) {
            self.values.iter_mut().for_each(MetricValue::reset);
        }

        fn needs_flush(&self) -> bool {
            self.values.iter().any(|v| !v.is_zero())
        }
    }

    #[derive(Clone, Copy)]
    struct MockMeasurementAttributes;

    impl MeasurementAttributeSet for MockMeasurementAttributes {
        const CARDINALITY: usize = 1;
        const DESCRIPTORS: &'static [MeasurementAttributeDescriptor] =
            &[MeasurementAttributeDescriptor {
                key: "outcome",
                variants: &["success"],
            }];

        fn bucket_index(&self) -> usize {
            0
        }
    }

    #[derive(Debug)]
    struct MockAttributeSet {
        // Store the attribute values as owned data that we can return references to
        attribute_values: Vec<AttributeValue>,
    }

    impl MockAttributeSet {
        fn new(value: String) -> Self {
            let attribute_values = vec![AttributeValue::String(value)];
            Self { attribute_values }
        }
    }

    impl AttributeSetHandler for MockAttributeSet {
        fn descriptor(&self) -> &'static AttributesDescriptor {
            &MOCK_ATTRIBUTES_DESCRIPTOR
        }

        fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
            std::borrow::Cow::Borrowed(&self.attribute_values)
        }
    }

    impl AttributeSetKeySchema for MockAttributeSet {
        const KEY_SCHEMA: &'static [crate::attributes::AttributeKeySchema] =
            &[crate::attributes::AttributeKeySchema::Key("test_key")];
    }

    impl RegistrationMetricSetHandler for MockMetricSet {
        type RegistrationAttributes = MockAttributeSet;
    }

    impl MeasurementMetricSetHandler for MockMetricSet {
        type MeasurementAttributes = MockMeasurementAttributes;
    }

    #[test]
    fn test_telemetry_registry_new() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    #[test]
    fn test_telemetry_registry_clone_shared_state() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let telemetry_registry_clone = telemetry_registry.clone();

        let attrs = MockAttributeSet::new("test_value".to_string());
        let _metric_set: MetricSet<MockMetricSet> = telemetry_registry.register_metric_set(attrs);

        assert_eq!(telemetry_registry.metric_set_count(), 1);
        assert_eq!(telemetry_registry_clone.metric_set_count(), 1);
        assert_eq!(telemetry_registry.entity_count(), 1);
        assert_eq!(telemetry_registry_clone.entity_count(), 1);
    }

    /// Scenario: a dirty metric set is unregistered while deferred unregistration is enabled.
    /// Guarantees: the last accumulated values are exported exactly once before the registry entry is removed.
    #[test]
    fn test_dirty_unregistration_is_retained_until_one_final_export() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        telemetry_registry
            .registry
            .lock()
            .metrics
            .set_has_metric_exporter();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("final".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));
        assert_eq!(telemetry_registry.metric_set_count(), 1);
        assert_eq!(telemetry_registry.entity_count(), 1);

        let final_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(final_batch.metric_sets.len(), 1);
        assert_eq!(
            final_batch.metric_sets[0].values,
            vec![MetricValue::U64(13), MetricValue::U64(21)]
        );
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
        assert!(
            telemetry_registry
                .drain_metric_export_batch_at(u64::MAX)
                .is_empty(),
            "a deferred unregister must be exported exactly once"
        );
    }

    #[test]
    fn test_dirty_unregistration_does_not_leak_without_its_export() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("final".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    fn scraped_values(registry: &TelemetryRegistryHandle) -> Vec<Vec<MetricValue>> {
        let mut scraped = Vec::new();
        registry.visit_current_metrics(|_, _, iter| {
            scraped.push(iter.map(|(_, value)| value.clone()).collect());
        });
        scraped
    }

    /// Scenario: a metric set is unregistered while an unregister grace period is configured.
    /// Guarantees: a scraper still sees the final values (and the entity) until the grace
    /// period ends.
    #[test]
    fn test_unregistration_grace_keeps_final_values_scrapeable() {
        let telemetry_registry =
            TelemetryRegistryHandle::with_unregister_grace(Duration::from_secs(3600));
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("grace".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));

        assert_eq!(telemetry_registry.metric_set_count(), 1);
        assert_eq!(telemetry_registry.entity_count(), 1);
        assert_eq!(
            scraped_values(&telemetry_registry),
            vec![vec![MetricValue::U64(13), MetricValue::U64(21)]]
        );
    }

    /// Scenario: a producer's terminal snapshot is accumulated after its metric set was
    /// unregistered, but within the grace period.
    /// Guarantees: the late snapshot is counted instead of silently dropped.
    #[test]
    fn test_unregistration_grace_accepts_late_snapshots() {
        let telemetry_registry =
            TelemetryRegistryHandle::with_unregister_grace(Duration::from_secs(3600));
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("late".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(1), MetricValue::U64(2)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(10), MetricValue::U64(20)],
        );

        assert_eq!(
            scraped_values(&telemetry_registry),
            vec![vec![MetricValue::U64(11), MetricValue::U64(22)]]
        );
    }

    /// Scenario: the grace period of an unregistered metric set elapses.
    /// Guarantees: a sweep before the deadline keeps it; a sweep at the deadline removes it and
    /// releases its entity even though its values were never exported (no exporter exists).
    #[test]
    fn test_unregistration_grace_expires() {
        let grace = Duration::from_secs(30);
        let telemetry_registry = TelemetryRegistryHandle::with_unregister_grace(grace);
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("expired".to_owned()));
        let metrics_key = metric_set.metric_set_key();
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );

        let unregistered_at = Instant::now();
        let deadline = unregistered_at + grace;
        assert!(telemetry_registry.unregister_metric_set_at(metrics_key, unregistered_at));
        assert_eq!(
            telemetry_registry.next_metric_unregister_deadline(),
            Some(deadline)
        );

        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(deadline - Duration::from_millis(1)),
            Some(deadline)
        );
        assert_eq!(telemetry_registry.metric_set_count(), 1);

        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(deadline),
            None
        );
        assert!(scraped_values(&telemetry_registry).is_empty());
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: metric sets are unregistered at different times.
    /// Guarantees: a sweep removes only the expired ones, in deadline order, and reports the
    /// next deadline.
    #[test]
    fn test_unregistration_grace_sweeps_in_deadline_order() {
        let grace = Duration::from_secs(30);
        let telemetry_registry = TelemetryRegistryHandle::with_unregister_grace(grace);
        let first: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("first".to_owned()));
        let second: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("second".to_owned()));

        let start = Instant::now();
        let later = start + Duration::from_secs(10);
        assert!(telemetry_registry.unregister_metric_set_at(first.metric_set_key(), start));
        assert!(telemetry_registry.unregister_metric_set_at(second.metric_set_key(), later));
        // A repeated unregister must not queue a second deadline.
        assert!(telemetry_registry.unregister_metric_set_at(first.metric_set_key(), later));

        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(start + grace),
            Some(later + grace)
        );
        assert_eq!(telemetry_registry.metric_set_count(), 1);
        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(later + grace),
            None
        );
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: an exporter exists and an expired metric set still has unexported values.
    /// Guarantees: the sweep keeps it until the export commit removes it, so the final values
    /// are exported exactly once.
    #[test]
    fn test_unregistration_grace_expired_dirty_waits_for_export() {
        let grace = Duration::from_secs(30);
        let telemetry_registry = TelemetryRegistryHandle::with_unregister_grace(grace);
        telemetry_registry
            .registry
            .lock()
            .metrics
            .set_has_metric_exporter();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("dirty".to_owned()));
        let metrics_key = metric_set.metric_set_key();
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );

        // The export commit checks readiness against the wall clock, so the
        // deadline must already be in the past.
        let Some(unregistered_at) = Instant::now().checked_sub(grace * 2) else {
            return;
        };
        assert!(telemetry_registry.unregister_metric_set_at(metrics_key, unregistered_at));
        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(Instant::now()),
            None
        );
        assert_eq!(telemetry_registry.metric_set_count(), 1);

        let final_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(
            final_batch.metric_sets[0].values,
            vec![MetricValue::U64(13), MetricValue::U64(21)]
        );
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: an export removes an expired metric set before its queued deadline is swept.
    /// Guarantees: the sweep skips the stale queue entry.
    #[test]
    fn test_unregistration_grace_sweep_skips_entries_removed_by_export() {
        let grace = Duration::from_secs(30);
        let telemetry_registry = TelemetryRegistryHandle::with_unregister_grace(grace);
        telemetry_registry
            .registry
            .lock()
            .metrics
            .set_has_metric_exporter();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("stale".to_owned()));
        let metrics_key = metric_set.metric_set_key();
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );
        let Some(unregistered_at) = Instant::now().checked_sub(grace * 2) else {
            return;
        };
        assert!(telemetry_registry.unregister_metric_set_at(metrics_key, unregistered_at));

        let _ = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert!(
            telemetry_registry
                .next_metric_unregister_deadline()
                .is_some()
        );

        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(Instant::now()),
            None
        );
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: several metric sets are unregistered while a grace period is configured.
    /// Guarantees: only the first queued deadline notifies the collector.
    #[tokio::test]
    async fn test_unregistration_grace_notifies_on_first_deadline_only() {
        let telemetry_registry =
            TelemetryRegistryHandle::with_unregister_grace(Duration::from_secs(30));
        let notify = telemetry_registry.unregister_notify();
        let first: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("first".to_owned()));
        let second: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("second".to_owned()));

        assert!(telemetry_registry.unregister_metric_set(first.metric_set_key()));
        assert!(telemetry_registry.unregister_metric_set(second.metric_set_key()));

        let wait = Duration::from_millis(10);
        assert!(
            tokio::time::timeout(wait, notify.notified()).await.is_ok(),
            "the first deadline must notify"
        );
        assert!(
            tokio::time::timeout(wait, notify.notified()).await.is_err(),
            "later deadlines must not notify again"
        );
    }

    /// Scenario: deferred ITS export and an unregister grace period are both active.
    /// Guarantees: committing the final export does not remove the metric set before the grace
    /// period ends, and the values are exported exactly once.
    #[test]
    fn test_unregistration_grace_outlives_final_its_export() {
        let telemetry_registry =
            TelemetryRegistryHandle::with_unregister_grace(Duration::from_secs(3600));
        telemetry_registry
            .registry
            .lock()
            .metrics
            .set_has_metric_exporter();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("its".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));

        let final_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(final_batch.metric_sets.len(), 1);
        assert_eq!(telemetry_registry.metric_set_count(), 1);
        assert_eq!(telemetry_registry.entity_count(), 1);
        assert!(
            telemetry_registry
                .drain_metric_export_batch_at(u64::MAX)
                .is_empty(),
            "a retained metric set must not be exported again"
        );
        assert_eq!(
            scraped_values(&telemetry_registry),
            vec![vec![MetricValue::U64(13), MetricValue::U64(21)]]
        );

        let after_deadline = Instant::now() + Duration::from_secs(3601);
        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(after_deadline),
            None
        );
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: without an ITS collector, a direct export is in flight when the metric set is
    /// unregistered, and a newer snapshot arrives before the export commits.
    /// Guarantees: the commit keeps the metric set so the newer snapshot is exported by the next
    /// export, which then completes the unregister.
    #[test]
    fn test_direct_export_commit_keeps_snapshot_reported_during_export() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("direct".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(1), MetricValue::U64(2)],
        );
        let export = telemetry_registry.begin_metric_export_batch_at(u64::MAX);
        assert!(telemetry_registry.unregister_metric_set(metrics_key));
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(10), MetricValue::U64(20)],
        );
        let first_batch = export.commit();
        assert_eq!(
            first_batch.metric_sets[0].values,
            vec![MetricValue::U64(1), MetricValue::U64(2)]
        );
        assert_eq!(
            telemetry_registry.metric_set_count(),
            1,
            "the snapshot reported during the export must not be dropped"
        );

        let final_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(final_batch.metric_sets.len(), 1);
        assert_eq!(
            final_batch.metric_sets[0].values,
            vec![MetricValue::U64(10), MetricValue::U64(20)]
        );
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: without a collector and with no grace period, a one-off export of the metric
    /// set's values completes, then the set is unregistered while holding newer unexported values.
    /// Guarantees: matches the pre-grace behavior. A completed export does not switch on retention,
    /// so the dirty unregister removes the entry and its entity immediately.
    #[test]
    fn test_direct_export_does_not_retain_later_dirty_unregistration() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("standalone".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        // A one-off export of the set's values completes first; it must not
        // enable dirty retention for later unregisters.
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(3), MetricValue::U64(5)],
        );
        let first_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(
            first_batch.metric_sets[0].values,
            vec![MetricValue::U64(3), MetricValue::U64(5)]
        );

        // A newer snapshot arrives and the set is then unregistered while dirty.
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(13), MetricValue::U64(21)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: without a collector and with a grace period, a direct export picks up a set that
    /// was already deferred for grace, and a newer snapshot arrives before the export commits.
    /// Guarantees: the export taking the pending unregister keeps the set past the grace deadline
    /// until the newer snapshot is exported, which then completes the unregister.
    #[test]
    fn test_unregistration_grace_export_during_grace_keeps_late_snapshot() {
        let grace = Duration::from_secs(30);
        let telemetry_registry = TelemetryRegistryHandle::with_unregister_grace(grace);
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("grace".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(1), MetricValue::U64(2)],
        );

        // The commit checks readiness against the wall clock, so the deadline
        // must already be in the past once the export completes.
        let Some(unregistered_at) = Instant::now().checked_sub(grace * 2) else {
            return;
        };
        assert!(telemetry_registry.unregister_metric_set_at(metrics_key, unregistered_at));

        // A direct export takes the deferred set's values while a newer snapshot
        // arrives, so the set must survive the already-elapsed grace deadline.
        let export = telemetry_registry.begin_metric_export_batch_at(u64::MAX);
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(10), MetricValue::U64(20)],
        );
        let first_batch = export.commit();
        assert_eq!(
            first_batch.metric_sets[0].values,
            vec![MetricValue::U64(1), MetricValue::U64(2)]
        );
        assert_eq!(
            telemetry_registry.metric_set_count(),
            1,
            "the snapshot reported during the export must not be dropped"
        );
        assert_eq!(
            telemetry_registry.reap_expired_metric_unregisters(Instant::now()),
            None
        );
        assert_eq!(telemetry_registry.metric_set_count(), 1);

        let final_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(final_batch.metric_sets.len(), 1);
        assert_eq!(
            final_batch.metric_sets[0].values,
            vec![MetricValue::U64(10), MetricValue::U64(20)]
        );
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    #[test]
    fn test_registration_attribute_metric_set_routes() {
        let registry = TelemetryRegistryHandle::new();
        let registration_attributes = MockAttributeSet::new("registration".to_string());

        let registered: MetricSet<MockMetricSet> = registry
            .register_metric_set_with_registration_attributes(
                MockAttributeSet::new("new-entity".to_string()),
                &registration_attributes,
            );
        let entity = registry.register_entity(MockAttributeSet::new("existing-entity".to_string()));
        let existing: MetricSet<MockMetricSet> = registry
            .register_metric_set_with_registration_attributes_for_entity(
                entity,
                &registration_attributes,
            );
        let combined: MeasurementMetricSet<MockMetricSet> = registry
            .register_metric_set_with_registration_and_measurement_attributes(
                MockAttributeSet::new("combined-entity".to_string()),
                &registration_attributes,
            );
        let combined_existing: MeasurementMetricSet<MockMetricSet> = registry
            .register_metric_set_with_registration_and_measurement_attributes_for_entity(
                entity,
                &registration_attributes,
            );

        assert_ne!(registered.entity_key(), existing.entity_key());
        assert_eq!(existing.entity_key(), entity);
        assert_ne!(combined.entity_key(), combined_existing.entity_key());
        assert_eq!(combined_existing.entity_key(), entity);
    }

    #[test]
    fn test_telemetry_registry_concurrent_access() {
        use std::thread;

        let telemetry_registry = TelemetryRegistryHandle::new();
        let mut handles = Vec::new();

        for i in 0u64..5 {
            let telemetry_registry_clone = telemetry_registry.clone();
            let thread_handle = thread::spawn(move || {
                let attrs = MockAttributeSet::new(format!("value_{i}"));
                let metric_set: MetricSet<MockMetricSet> =
                    telemetry_registry_clone.register_metric_set(attrs);
                let metrics_key = metric_set.key;

                telemetry_registry_clone.accumulate_metric_set_snapshot(
                    metrics_key,
                    0,
                    &[MetricValue::from(i * 10), MetricValue::from(i * 20)],
                );
            });
            handles.push(thread_handle);
        }

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(telemetry_registry.metric_set_count(), 5);
        assert_eq!(telemetry_registry.entity_count(), 5);
    }

    #[test]
    fn test_export_drain_does_not_consume_the_next_accumulation_window() {
        use std::thread;

        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("test_value".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(3), MetricValue::U64(5)],
        );
        let first_batch = telemetry_registry.drain_metric_export_batch_at(10);

        // Keep the owned first batch alive while another thread accumulates the
        // next window. Encoding or downstream backpressure must not hold the
        // registry lock or cause the new snapshot to join the drained batch.
        let next_registry = telemetry_registry.clone();
        thread::spawn(move || {
            next_registry.accumulate_metric_set_snapshot(
                metrics_key,
                0,
                &[MetricValue::U64(7), MetricValue::U64(11)],
            );
        })
        .join()
        .expect("next-window accumulation thread should complete");

        assert_eq!(first_batch.metric_sets.len(), 1);
        assert_eq!(
            first_batch.metric_sets[0].values,
            vec![MetricValue::U64(3), MetricValue::U64(5)]
        );

        let second_batch = telemetry_registry.drain_metric_export_batch_at(20);
        assert_eq!(second_batch.metric_sets.len(), 1);
        assert_eq!(
            second_batch.metric_sets[0].values,
            vec![MetricValue::U64(7), MetricValue::U64(11)]
        );
        assert!(
            telemetry_registry
                .drain_metric_export_batch_at(30)
                .is_empty(),
            "the second window must be exported exactly once"
        );
    }

    #[test]
    fn test_dropped_export_restores_values_and_defers_unregistration() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set: MetricSet<MockMetricSet> =
            telemetry_registry.register_metric_set(MockAttributeSet::new("retry".to_owned()));
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(3), MetricValue::U64(5)],
        );
        let export = telemetry_registry.begin_metric_export_batch_at(u64::MAX);
        assert_eq!(
            export.batch().metric_sets[0].values,
            vec![MetricValue::U64(3), MetricValue::U64(5)]
        );

        // Values collected while delivery is in flight belong to the next
        // window, but must be merged with the failed window on rollback.
        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(7), MetricValue::U64(11)],
        );
        assert!(telemetry_registry.unregister_metric_set(metrics_key));
        assert_eq!(telemetry_registry.metric_set_count(), 1);
        drop(export);

        let retry = telemetry_registry.begin_metric_export_batch_at(u64::MAX);
        assert_eq!(
            retry.batch().metric_sets[0].values,
            vec![MetricValue::U64(10), MetricValue::U64(16)]
        );
        let _ = retry.commit();
        assert_eq!(telemetry_registry.metric_set_count(), 0);
        assert_eq!(telemetry_registry.entity_count(), 0);
    }

    /// Scenario: `try_visit_admin_metrics_and_reset` returns an error on the second
    /// active metric set while a third active metric set has not yet been visited.
    /// Guarantees: Iteration stops on the error, no admin buckets are reset, and a
    /// subsequent succeeding call visits and resets all three sets without touching
    /// pending ITS export state.
    #[test]
    fn test_try_visit_admin_metrics_and_reset_preserves_state_on_error() {
        let registry = TelemetryRegistryHandle::new();
        let sets: Vec<MetricSet<MockMetricSet>> = ["first", "second", "third"]
            .into_iter()
            .map(|name| registry.register_metric_set(MockAttributeSet::new(name.to_owned())))
            .collect();
        for (idx, set) in sets.iter().enumerate() {
            let base = (idx as u64 + 1) * 10;
            registry.accumulate_metric_set_snapshot(
                set.metric_set_key(),
                0,
                &[MetricValue::U64(base), MetricValue::U64(base + 1)],
            );
        }

        let mut seen_before_err = 0usize;
        let err = registry
            .try_visit_admin_metrics_and_reset(|_, _, _| {
                seen_before_err += 1;
                if seen_before_err == 2 {
                    Err("conflict")
                } else {
                    Ok(())
                }
            })
            .expect_err("visitor error should abort reset");
        assert_eq!(err, "conflict");
        assert_eq!(
            seen_before_err, 2,
            "iteration should stop immediately after the first visitor error"
        );

        // Every active metric set must still hold its accumulated values.
        let mut after_err = scraped_values(&registry);
        after_err.sort_by_key(|vals| match vals[0] {
            MetricValue::U64(v) => v,
            _ => 0,
        });
        assert_eq!(
            after_err,
            vec![
                vec![MetricValue::U64(10), MetricValue::U64(11)],
                vec![MetricValue::U64(20), MetricValue::U64(21)],
                vec![MetricValue::U64(30), MetricValue::U64(31)],
            ]
        );

        // A succeeding visit resets all three admin buckets while keeping ITS export data.
        let mut seen_ok = 0usize;
        let ok: Result<(), &'static str> = registry.try_visit_admin_metrics_and_reset(|_, _, _| {
            seen_ok += 1;
            Ok(())
        });
        assert_eq!(ok, Ok(()));
        assert_eq!(seen_ok, 3);
        assert!(scraped_values(&registry).is_empty());

        let export_batch = registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(export_batch.metric_sets.len(), 3);
    }

    /// Scenario: an idle metric set receives its first snapshot from another thread
    /// while `try_visit_admin_metrics_and_reset` is actively visiting the registry.
    /// Guarantees: the single registry lock keeps the new activation out of the
    /// in-flight pass and prevents the commit reset from discarding the new snapshot.
    #[test]
    fn test_try_visit_admin_metrics_and_reset_blocks_concurrent_activation_until_commit() {
        use std::sync::mpsc;
        use std::thread;

        let registry = TelemetryRegistryHandle::new();
        let first: MetricSet<MockMetricSet> =
            registry.register_metric_set(MockAttributeSet::new("first".to_owned()));
        let second: MetricSet<MockMetricSet> =
            registry.register_metric_set(MockAttributeSet::new("second".to_owned()));
        let second_key = second.metric_set_key();

        // Only `first` is active initially; `second` is registered but idle.
        registry.accumulate_metric_set_snapshot(
            first.metric_set_key(),
            0,
            &[MetricValue::U64(10), MetricValue::U64(20)],
        );

        let (start_tx, start_rx) = mpsc::channel();
        let (armed_tx, armed_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let bg_registry = registry.clone();
        let producer = thread::spawn(move || {
            start_rx.recv().expect("start signal should arrive");
            armed_tx
                .send(())
                .expect("armed acknowledgement should send");
            bg_registry.accumulate_metric_set_snapshot(
                second_key,
                0,
                &[MetricValue::U64(30), MetricValue::U64(40)],
            );
            done_tx.send(()).expect("completion signal should send");
        });

        let mut visited = Vec::new();
        let mut signalled = false;
        let res: Result<(), &'static str> =
            registry.try_visit_admin_metrics_and_reset(|_, _, iter| {
                visited.push(iter.map(|(_, value)| value.clone()).collect::<Vec<_>>());
                if !signalled {
                    signalled = true;
                    start_tx.send(()).expect("start signal should send");
                    armed_rx
                        .recv()
                        .expect("background thread should acknowledge start");
                    // The registry mutex is still held, so the producer cannot
                    // have finished accumulating into `second` yet.
                    assert!(
                        matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
                        "concurrent snapshot must block until visit and reset release the lock"
                    );
                }
                Ok(())
            });
        assert_eq!(res, Ok(()));

        producer
            .join()
            .expect("concurrent producer thread should complete");
        done_rx
            .recv()
            .expect("producer should complete after lock release");

        assert_eq!(
            visited,
            vec![vec![MetricValue::U64(10), MetricValue::U64(20)]]
        );
        assert_eq!(
            scraped_values(&registry),
            vec![vec![MetricValue::U64(30), MetricValue::U64(40)]],
            "reset must clear only `first` and preserve `second`'s post-lock snapshot"
        );
    }

    /// Scenario: `try_collect_admin_metrics_and_reset` finishes visiting all active
    /// metric sets, then `finalize` returns an error on the collected state.
    /// Guarantees: no admin buckets are reset when `finalize` fails, while a later
    /// succeeding `finalize` returns its value, resets admin buckets, and leaves
    /// ITS export data untouched.
    #[test]
    fn test_try_collect_admin_metrics_and_reset_preserves_state_on_finalize_error() {
        let registry = TelemetryRegistryHandle::new();
        let ms1: MetricSet<MockMetricSet> =
            registry.register_metric_set(MockAttributeSet::new("a".to_owned()));
        let ms2: MetricSet<MockMetricSet> =
            registry.register_metric_set(MockAttributeSet::new("b".to_owned()));

        registry.accumulate_metric_set_snapshot(
            ms1.metric_set_key(),
            0,
            &[MetricValue::U64(10), MetricValue::U64(11)],
        );
        registry.accumulate_metric_set_snapshot(
            ms2.metric_set_key(),
            0,
            &[MetricValue::U64(20), MetricValue::U64(21)],
        );

        let err: Result<usize, &'static str> = registry.try_collect_admin_metrics_and_reset(
            0usize,
            |count, _, _, _| {
                *count += 1;
                Ok(())
            },
            |count| {
                assert_eq!(count, 2);
                Err("post-visit conflict")
            },
        );
        assert_eq!(err, Err("post-visit conflict"));

        let mut after_err = scraped_values(&registry);
        after_err.sort_by_key(|vals| match vals[0] {
            MetricValue::U64(v) => v,
            _ => 0,
        });
        assert_eq!(
            after_err,
            vec![
                vec![MetricValue::U64(10), MetricValue::U64(11)],
                vec![MetricValue::U64(20), MetricValue::U64(21)],
            ]
        );

        let ok: Result<usize, &'static str> = registry.try_collect_admin_metrics_and_reset(
            0usize,
            |count, _, _, _| {
                *count += 1;
                Ok(())
            },
            Ok,
        );
        assert_eq!(ok, Ok(2));
        assert!(scraped_values(&registry).is_empty());

        let export_batch = registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(export_batch.metric_sets.len(), 2);
    }
}
