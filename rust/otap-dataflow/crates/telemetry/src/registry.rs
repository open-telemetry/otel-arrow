// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The telemetry registry component combining entity and metrics registries (see the ITS diagram
//! architecture in the main [README.md](../README.md) file of this crate.

use crate::attributes::{AttributeSetHandler, CapturedAttributes, MeasurementAttributeSet};
use crate::descriptor::{MeasurementAttributeDescriptor, MetricsDescriptor};
use crate::entity::{
    Entity, EntityAttributeSet, EntityRecord, EntityRegistry, NewEntity, ScopeAttribute, Uid,
    report_rejections,
};
use crate::metrics::{
    MAX_LEFTOVER_BUCKETS, MeasurementMetricSet, MeasurementMetricSetHandler, MetricExportBatch,
    MetricExportCheckpoint, MetricSet, MetricSetHandler, MetricSetRegistry, MetricValue,
    MetricsIterator, RegistrationMetricSetHandler,
    report_rejections as report_metric_set_rejections,
};
use crate::reporter::MetricsFlushHandle;
use crate::semconv::SemConvRegistry;
use crate::{otel_debug, otel_warn};
use parking_lot::Mutex;
use slotmap::{Key, new_key_type};
use std::fmt::Debug;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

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
/// is removed, and never resolves to another entity, even in another registry.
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

    /// Returns the uid of the entity.
    #[must_use]
    pub const fn uid(self) -> Uid {
        self.uid
    }

    /// Returns the registry index and version as one integer, which is unique among
    /// the entities of one registry.
    pub(crate) fn as_u64(self) -> u64 {
        self.slot.data().as_ffi()
    }
}

/// A null handle, which never resolves to an entity. A refused registration returns it.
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
}

/// An owned metrics export that is committed only after downstream delivery.
///
/// Dropping this value without calling [`Self::commit`] restores resettable
/// values to the registry, merging them with values accumulated while the
/// export was in flight. Current-value instruments retain their newest value
/// and are marked dirty so the next export retries them.
///
/// Metric sets that were removed since the export started are kept apart from the
/// registered ones, and the next export contains them unchanged.
#[derive(Debug)]
#[must_use = "an uncommitted metrics export is rolled back when dropped"]
pub struct MetricExportTransaction {
    registry: TelemetryRegistryHandle,
    /// Kept in an `Option` so commit can take ownership and disarm [`Drop`].
    batch: Option<MetricExportBatch>,
    /// Parallel to `batch.metric_sets`; maps owned values back to registry entries.
    checkpoints: Vec<MetricExportCheckpoint>,
    /// See [`MAX_LEFTOVER_BUCKETS`].
    max_leftover_buckets: usize,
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
        let lost = {
            let metrics = &mut self.registry.registry.lock().metrics;
            metrics.commit_export_batch(&self.checkpoints);
            std::mem::take(&mut metrics.lost_leftovers)
        };
        if lost > 0 {
            otel_warn!(
                "registry.export.leftovers.recovered",
                dropped = lost,
                message = "An export succeeded again; this many metric set buckets of deleted entities were lost"
            );
        }
        self.checkpoints.clear();
        self.batch.take().expect("export transaction has a batch")
    }
}

impl Drop for MetricExportTransaction {
    fn drop(&mut self) {
        let Some(batch) = self.batch.take() else {
            return;
        };
        let checkpoints = std::mem::take(&mut self.checkpoints);
        let (dropped, first) = {
            let metrics = &mut self.registry.registry.lock().metrics;
            metrics.rollback_export_batch(&batch, &checkpoints);
            let first = metrics.lost_leftovers == 0;
            let dropped = metrics.keep_leftovers(batch, checkpoints, self.max_leftover_buckets);
            (dropped, first)
        };
        if first && !dropped.is_empty() {
            otel_warn!(
                "registry.export.leftovers.dropped",
                dropped = dropped.len(),
                limit = self.max_leftover_buckets,
                message = "Exports keep failing; the oldest metric set buckets of deleted entities are lost until an export succeeds"
            );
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
    /// Creates a new `TelemetryRegistryHandle` .
    #[must_use]
    pub fn new() -> Self {
        Self {
            registry: Arc::default(),
            metrics_flusher: Arc::default(),
        }
    }

    pub(crate) fn configure_metrics_collector(&self, flusher: MetricsFlushHandle) {
        *self.metrics_flusher.lock() = Some(flusher);
    }

    /// Flushes snapshots accepted by the internal metrics collector, if one is configured.
    pub async fn flush_pending_metrics(&self) -> Result<(), crate::error::Error> {
        let flusher = self.metrics_flusher.lock().clone();
        match flusher {
            Some(flusher) => flusher.flush().await,
            None => Ok(()),
        }
    }

    /// Registers a new entity and returns its handle.
    ///
    /// Every call creates a distinct entity with a fresh uid, whatever its
    /// attributes. It stays registered until it is removed with [`Self::unregister_tree`],
    /// alone or as a part of another entity.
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
    /// target with an undeclared type is kept, because it exists. If the entity is
    /// `part_of` something that is not registered, nothing is registered and the null
    /// key is returned, which refuses everything registered below it too.
    pub fn register_entity<E: Entity>(
        &self,
        entity: E,
        extra_scope: &[ScopeAttribute],
    ) -> EntityKey {
        self.register_entity_with(entity, extra_scope, cfg!(debug_assertions))
    }

    /// Registers an entity. An invalid registration panics if `strict`, and is
    /// logged otherwise. Tests use this to cover the behavior of release builds.
    pub(crate) fn register_entity_with<E: Entity>(
        &self,
        entity: E,
        extra_scope: &[ScopeAttribute],
        strict: bool,
    ) -> EntityKey {
        let entity = NewEntity::new(&entity, extra_scope);
        let registered = self.registry.lock().entities.register(entity);
        if strict && !registered.rejections.is_empty() {
            // The caller never receives the key, so nothing else could remove it.
            self.unregister_tree(registered.key);
        }
        report_rejections(E::TYPE, registered.key, &registered.rejections, strict);
        if let Some(scope) = registered.scope {
            otel_debug!(
                "registry.define_entity",
                schema = E::TYPE,
                uid = %registered.key.uid(),
                definition = scope.attributes_to_string()
            );
        }
        registered.key
    }

    /// Returns the type, attributes and relationships of a registered entity.
    ///
    /// The registry lock is held for one lookup.
    #[must_use]
    pub fn entity(&self, entity_key: EntityKey) -> Option<Arc<EntityRecord>> {
        self.registry.lock().entities.get_record(entity_key)
    }

    /// Returns every registered entity, in no particular order.
    ///
    /// The result is consistent: the target of every relationship is in it too. The
    /// registry lock is held while one pointer per entity is copied.
    #[must_use]
    pub fn entities(&self) -> Vec<Arc<EntityRecord>> {
        self.registry.lock().entities.records()
    }

    /// Removes an entity, all its `part_of` descendants, and all their metric sets,
    /// including values that no export has collected yet. An export that is in flight
    /// keeps the values it collected, even if it has to be repeated. Does nothing if the
    /// entity is not registered.
    ///
    /// The registry lock is held for a time proportional to the number of entities and
    /// metric sets removed, and to the number of siblings of the entity. The memory is
    /// freed after that.
    ///
    /// # Panics
    ///
    /// With debug assertions, panics if a remaining entity refers to a removed one, unless
    /// the thread is already panicking. The check looks at every registered entity.
    pub fn unregister_tree(&self, root: EntityKey) {
        let mut reg = self.registry.lock();
        let tree = reg.entities.tree(root);
        if cfg!(debug_assertions)
            && !std::thread::panicking()
            && let Some((source, relationship)) = reg.entities.reference_into(&tree)
        {
            drop(reg);
            panic!(
                "the `{}` entity {} is still `{}` the entity {}, which is being removed",
                source.entity_type(),
                source.key().uid(),
                relationship.r#type,
                relationship.target.uid()
            );
        }
        let metric_sets = reg.metrics.remove_all_of(&tree);
        let entities = reg.entities.remove_tree(&tree);
        drop(reg);
        drop((metric_sets, entities));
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

    /// Registers a metric set on an entity after checking it. An invalid registration
    /// panics if `strict`, before anything is registered, and is logged otherwise. Without
    /// a registered entity, `register` gets the null key, see [`MetricSetRegistry`].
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
            let owner = match registry.entities.get(entity_key) {
                Some(_) => entity_key,
                None => EntityKey::default(),
            };
            Some(register(
                &mut registry.metrics,
                owner,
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
    /// the other metric sets of the entity. Logging happens after it.
    ///
    /// # Panics
    ///
    /// With debug assertions, panics if a data point attribute key has more than one
    /// source or repeats a scope attribute, if the entity already has a metric with the
    /// same full name and registration attributes, or if the entity is not registered.
    /// Without them, an error is logged and the metric set is registered unchanged, or not
    /// at all if there is no entity. Its handle is then safe to use but records nothing.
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
            MetricSetRegistry::register::<M>,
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
            MetricSetRegistry::register_with_measurement_attributes::<M>,
        )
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
            max_leftover_buckets: MAX_LEFTOVER_BUCKETS,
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
            &'a EntityAttributeSet,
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
            &'a EntityAttributeSet,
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
    use crate::metrics::otlp::MetricsOtlpEncoder;
    use crate::testing::{capture_events, register_test_entity, register_test_metric_set};
    use otel_arrow_dfe_pdata::OtlpProtoBytes;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{metric, number_data_point};
    use prost::Message as _;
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
        const KEY_SCHEMA: &'static [&'static str] = &["test_key"];
    }

    impl RegistrationMetricSetHandler for MockMetricSet {
        type RegistrationAttributes = MockAttributeSet;
    }

    impl MeasurementMetricSetHandler for MockMetricSet {
        type MeasurementAttributes = MockMeasurementAttributes;
    }

    fn register_metric_set(
        registry: &TelemetryRegistryHandle,
        value: &str,
    ) -> MetricSet<MockMetricSet> {
        register_test_metric_set(registry, &[("test_key", value)])
    }

    fn scraped_values(registry: &TelemetryRegistryHandle) -> Vec<Vec<MetricValue>> {
        let mut scraped = Vec::new();
        registry.visit_current_metrics(|_, _, iter| {
            scraped.push(iter.map(|(_, value)| value.clone()).collect());
        });
        scraped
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

        let _metric_set = register_metric_set(&telemetry_registry, "test_value");

        assert_eq!(telemetry_registry.metric_set_count(), 1);
        assert_eq!(telemetry_registry_clone.metric_set_count(), 1);
        assert_eq!(telemetry_registry.entity_count(), 1);
        assert_eq!(telemetry_registry_clone.entity_count(), 1);
    }

    /// Scenario: a newer snapshot arrives while an export is in flight, which is then committed.
    /// Guarantees: the next export contains the newer snapshot.
    #[test]
    fn test_direct_export_commit_keeps_snapshot_reported_during_export() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set = register_metric_set(&telemetry_registry, "direct");
        let metrics_key = metric_set.metric_set_key();

        telemetry_registry.accumulate_metric_set_snapshot(
            metrics_key,
            0,
            &[MetricValue::U64(1), MetricValue::U64(2)],
        );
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

        let final_batch = telemetry_registry.drain_metric_export_batch_at(u64::MAX);
        assert_eq!(final_batch.metric_sets.len(), 1);
        assert_eq!(
            final_batch.metric_sets[0].values,
            vec![MetricValue::U64(10), MetricValue::U64(20)]
        );
    }

    /// Scenario: metric sets with registration attributes, with and without measurement
    /// attributes, are registered on two entities.
    /// Guarantees: each metric set belongs to the entity it was registered on.
    #[test]
    fn test_registration_attribute_metric_set_routes() {
        let registry = TelemetryRegistryHandle::new();
        let registration_attributes = MockAttributeSet::new("registration".to_string());
        let plain_entity = register_test_entity(&registry, &[]);
        let combined_entity = register_test_entity(&registry, &[]);

        let plain: MetricSet<MockMetricSet> = registry
            .register_metric_set_with_registration_attributes_for_entity(
                plain_entity,
                &registration_attributes,
            );
        let combined: MeasurementMetricSet<MockMetricSet> = registry
            .register_metric_set_with_registration_and_measurement_attributes_for_entity(
                combined_entity,
                &registration_attributes,
            );

        assert_eq!(plain.entity_key(), plain_entity);
        assert_eq!(combined.entity_key(), combined_entity);
        assert_ne!(plain.entity_key(), combined.entity_key());
    }

    #[test]
    fn test_telemetry_registry_concurrent_access() {
        use std::thread;

        let telemetry_registry = TelemetryRegistryHandle::new();
        let mut handles = Vec::new();

        for i in 0u64..5 {
            let telemetry_registry_clone = telemetry_registry.clone();
            let thread_handle = thread::spawn(move || {
                let metric_set =
                    register_metric_set(&telemetry_registry_clone, &format!("value_{i}"));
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
        let metric_set = register_metric_set(&telemetry_registry, "test_value");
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
    fn test_dropped_export_restores_values() {
        let telemetry_registry = TelemetryRegistryHandle::new();
        let metric_set = register_metric_set(&telemetry_registry, "retry");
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
        drop(export);

        let retry = telemetry_registry.begin_metric_export_batch_at(u64::MAX);
        assert_eq!(
            retry.batch().metric_sets[0].values,
            vec![MetricValue::U64(10), MetricValue::U64(16)]
        );
        let _ = retry.commit();
    }

    fn values(first: u64, second: u64) -> Vec<MetricValue> {
        vec![MetricValue::U64(first), MetricValue::U64(second)]
    }

    fn accumulate(
        registry: &TelemetryRegistryHandle,
        metric_set: &MetricSet<MockMetricSet>,
        first: u64,
    ) {
        registry.accumulate_metric_set_snapshot(metric_set.metric_set_key(), 0, &values(first, 0));
    }

    /// Returns the `test_key` attribute and the first value of every metric set.
    fn exported(batch: &MetricExportBatch) -> Vec<(String, u64)> {
        batch
            .metric_sets
            .iter()
            .map(|metric_set| {
                let name = metric_set
                    .attributes
                    .iter_attributes()
                    .find_map(|(key, value)| (key == "test_key").then(|| value.to_string_value()))
                    .expect("every test entity has the attribute");
                (name, metric_set.values[0].to_u64_lossy())
            })
            .collect()
    }

    fn pairs(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
        expected
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect()
    }

    /// Scenario: an export fails with two metric sets. One was deleted and the other got new
    /// values while the export was in flight.
    /// Guarantees: live values merge with the newer ones. Deleted metric sets become
    /// leftovers with their attributes, values and window start, get the time of the next
    /// batch, and are in no admin metrics, entities or counts.
    #[test]
    fn failed_export_keeps_deleted_metric_sets_as_leftovers() {
        let registry = TelemetryRegistryHandle::new();
        let live = register_metric_set(&registry, "live");
        let deleted = register_metric_set(&registry, "deleted");
        accumulate(&registry, &live, 3);
        accumulate(&registry, &deleted, 5);

        let export = registry.begin_metric_export_batch();
        let first = export.batch().clone();
        registry.unregister_tree(deleted.entity_key());
        accumulate(&registry, &live, 4);
        drop(export);

        assert_eq!(registry.entity_count(), 1);
        assert_eq!(registry.entities().len(), 1);
        assert_eq!(registry.metric_set_count(), 1);
        assert_eq!(scraped_values(&registry), [values(7, 0)]);
        let mut admin = Vec::new();
        registry.visit_admin_metrics_and_reset(|_, _, metrics| {
            admin.push(metrics.map(|(_, value)| value.clone()).collect::<Vec<_>>());
        });
        assert_eq!(admin, [values(7, 0)]);

        let retry_time = first.time_unix_nano + 10;
        let retry = registry.drain_metric_export_batch_at(retry_time);
        assert_eq!(exported(&retry), pairs(&[("deleted", 5), ("live", 7)]));
        assert_eq!(retry.time_unix_nano, retry_time);
        let original = first
            .metric_sets
            .iter()
            .find(|metric_set| metric_set.entity_key == deleted.entity_key())
            .expect("the first batch has the metric set");
        let leftover = &retry.metric_sets[0];
        assert_eq!(leftover.entity_key, original.entity_key);
        assert!(Arc::ptr_eq(&leftover.attributes, &original.attributes));
        assert_eq!(leftover.values, original.values);
        assert_eq!(
            leftover.delta_start_time_unix_nano,
            original.delta_start_time_unix_nano
        );
        assert_eq!(
            leftover.cumulative_start_time_unix_nano,
            original.cumulative_start_time_unix_nano
        );
        assert!(
            registry
                .drain_metric_export_batch_at(retry_time + 10)
                .is_empty()
        );
    }

    /// Scenario: three exports fail and a fourth succeeds. Between them a live metric set
    /// gets new values, and another metric set is deleted during each of the first two.
    /// Guarantees: the successful export has every delta exactly once, with the leftovers
    /// first and the oldest of them at the front. The next export is empty.
    #[test]
    fn repeated_failures_export_every_delta_once() {
        let registry = TelemetryRegistryHandle::new();
        // Registered in the opposite order of their deletion.
        let [live, second, first] =
            ["live", "second", "first"].map(|name| register_metric_set(&registry, name));
        accumulate(&registry, &live, 1);
        accumulate(&registry, &first, 10);

        let export = registry.begin_metric_export_batch();
        registry.unregister_tree(first.entity_key());
        drop(export);

        accumulate(&registry, &live, 2);
        accumulate(&registry, &second, 20);
        let export = registry.begin_metric_export_batch();
        registry.unregister_tree(second.entity_key());
        drop(export);

        accumulate(&registry, &live, 4);
        let expected = pairs(&[("first", 10), ("second", 20), ("live", 7)]);
        let export = registry.begin_metric_export_batch();
        assert_eq!(exported(export.batch()), expected);
        drop(export);

        accumulate(&registry, &live, 8);
        let batch = registry.begin_metric_export_batch().commit();
        let expected = pairs(&[("first", 10), ("second", 20), ("live", 15)]);
        assert_eq!(exported(&batch), expected);
        assert!(registry.drain_metric_export_batch().is_empty());
    }

    /// Scenario: more deleted metric sets than the limit are in failed exports, together
    /// with a live one.
    /// Guarantees: the oldest leftovers are dropped first, and live values do not count or
    /// change. The first loss is logged, the next one is not, and the export that succeeds
    /// logs the total once. After that, a new loss is logged again.
    #[test]
    fn leftover_limit_drops_the_oldest() {
        let registry = TelemetryRegistryHandle::new();
        let live = register_metric_set(&registry, "live");
        accumulate(&registry, &live, 1);
        let fail_with = |name: &str| {
            let deleted = register_metric_set(&registry, name);
            accumulate(&registry, &deleted, 5);
            let mut export = registry.begin_metric_export_batch();
            export.max_leftover_buckets = 2;
            registry.unregister_tree(deleted.entity_key());
            let ((), warnings) = capture_events(
                "registry.export.leftovers.dropped",
                tracing::Level::WARN,
                "dropped",
                || drop(export),
            );
            warnings
        };

        assert!(fail_with("a").is_empty());
        assert!(fail_with("b").is_empty());
        assert_eq!(fail_with("c"), ["1"]);
        assert!(fail_with("d").is_empty());

        let succeed = || {
            capture_events(
                "registry.export.leftovers.recovered",
                tracing::Level::WARN,
                "dropped",
                || registry.drain_metric_export_batch(),
            )
        };
        let (batch, warnings) = succeed();
        assert_eq!(exported(&batch), pairs(&[("c", 5), ("d", 5), ("live", 1)]));
        assert_eq!(warnings, ["2"]);
        assert!(succeed().1.is_empty());

        assert!(fail_with("e").is_empty());
        assert!(fail_with("f").is_empty());
        assert_eq!(fail_with("g"), ["1"]);
    }

    /// Scenario: a new entity gets the same attributes as a deleted one whose metrics are
    /// a leftover, and both are in another failed export before one succeeds.
    /// Guarantees: their values are never merged, and each keeps its own entity. In the
    /// encoded request each has its own scope, value and window start, although their
    /// attributes are equal.
    #[test]
    fn leftovers_stay_apart_from_equal_live_entities() {
        let registry = TelemetryRegistryHandle::new();
        let deleted = register_metric_set(&registry, "same");
        accumulate(&registry, &deleted, 5);
        let export = registry.begin_metric_export_batch();
        registry.unregister_tree(deleted.entity_key());
        let live = register_metric_set(&registry, "same");
        drop(export);

        accumulate(&registry, &live, 7);
        drop(registry.begin_metric_export_batch());
        assert_eq!(scraped_values(&registry), [values(7, 0)]);

        let batch = registry.drain_metric_export_batch();
        assert_eq!(exported(&batch), pairs(&[("same", 5), ("same", 7)]));
        let entities: Vec<_> = batch.metric_sets.iter().map(|set| set.entity_key).collect();
        assert_eq!(entities, [deleted.entity_key(), live.entity_key()]);

        let encoded = MetricsOtlpEncoder::new(&[])
            .encode(&batch)
            .expect("the batch should be valid");
        let Some(OtlpProtoBytes::ExportMetricsRequest(bytes)) = encoded else {
            panic!("the batch should be encoded as metrics");
        };
        let request = ExportMetricsServiceRequest::decode(bytes).expect("a valid request");
        let scopes = &request.resource_metrics[0].scope_metrics;
        assert_eq!(scopes.len(), 2);
        assert_eq!(scopes[0].scope, scopes[1].scope);
        for (scope, (exported, value)) in scopes.iter().zip(batch.metric_sets.iter().zip([5, 7])) {
            let Some(metric::Data::Sum(sum)) = &scope.metrics[0].data else {
                panic!("the first metric should be a sum");
            };
            let [point] = sum.data_points.as_slice() else {
                panic!("a scope should have one data point: {sum:?}");
            };
            assert_eq!(point.value, Some(number_data_point::Value::AsInt(value)));
            assert_eq!(
                point.start_time_unix_nano,
                exported.delta_start_time_unix_nano
            );
            assert_eq!(point.time_unix_nano, batch.time_unix_nano);
        }
    }

    /// Scenario: the clock goes back before a leftover is exported again, and no live
    /// metric set is left that could raise the collection time.
    /// Guarantees: the batch time is not before the window or cumulative start.
    #[test]
    fn leftover_window_stays_valid_when_the_clock_goes_back() {
        let registry = TelemetryRegistryHandle::new();
        let deleted = register_metric_set(&registry, "deleted");
        let time = registry
            .drain_metric_export_batch_at(u64::MAX - 1)
            .time_unix_nano;
        accumulate(&registry, &deleted, 5);
        let export = registry.begin_metric_export_batch_at(u64::MAX);
        registry.unregister_tree(deleted.entity_key());
        drop(export);

        let batch = registry.drain_metric_export_batch_at(1);
        assert_eq!(batch.metric_sets[0].delta_start_time_unix_nano, time);
        assert_eq!(batch.time_unix_nano, time);
        assert!(batch.metric_sets[0].cumulative_start_time_unix_nano <= time);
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
            .map(|name| register_metric_set(&registry, name))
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
        let first = register_metric_set(&registry, "first");
        let second = register_metric_set(&registry, "second");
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
        let ms1 = register_metric_set(&registry, "a");
        let ms2 = register_metric_set(&registry, "b");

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
