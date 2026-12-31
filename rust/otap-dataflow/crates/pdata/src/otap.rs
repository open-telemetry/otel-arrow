// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module contains various types and methods for interacting with and manipulating
//! OTAP data / record batches

use arrow::array::RecordBatch;
use otel_arrow_dfe_config::SignalType;
use std::borrow::Cow;
use transform::transport_optimize::{
    RESOURCE_ID_COL_PATH, SCOPE_ID_COL_PATH, apply_transport_optimized_encodings,
    needs_id_decoding, remap_parent_ids, remove_transport_optimized_encodings,
};

use crate::{
    decode::record_message::RecordMessage,
    error::{self, Result},
    proto::opentelemetry::arrow::v1::ArrowPayloadType,
    schema::consts,
};

pub mod batching;

#[cfg(test)]
pub mod batching_tests;

/// filter support for the filter processor
pub mod filter;
pub mod groups;
pub mod memory;
pub mod raw_batch_store;
pub mod schema;
#[allow(missing_docs)]
pub mod transform;

/// Testing utilities for constructing OTAP batches in tests.
#[cfg(any(test, feature = "testing"))]
pub mod testing;

/// The OtapBatch enum is used to represent a batch of OTAP data.
#[derive(Clone, Debug, PartialEq)]
pub enum OtapArrowRecords {
    /// Represents a batch of logs data.
    Logs(Logs),
    /// Represents a batch of metrics data.
    Metrics(Metrics),
    /// Represents a batch of spans data.
    Traces(Traces),
}

/// Records ready for native views: all IDs used for grouping and lookup are decoded.
/// Keep this wrapper alive while using a view. Borrowed records are cloned only
/// when a non-empty batch needs decoding; owned records are updated in place.
///
/// Missing ID encoding metadata means transport encoding, per OTAP section 6.4.
/// Producers of plain IDs must mark them as `plain`.
///
/// Pass a `Cow` directly when available, rather than borrowing its contents.
/// Native views borrow this wrapper instead of accepting raw records:
/// ```
/// use otel_arrow_dfe_pdata::{DecodedOtapArrowRecords, OtapArrowRecords, views::otap::OtapLogsView};
/// # fn example(records: &OtapArrowRecords) -> Result<(), otel_arrow_dfe_pdata::error::Error> {
/// let decoded = DecodedOtapArrowRecords::try_from(records)?;
/// let view = OtapLogsView::try_from(&decoded)?;
/// # Ok(())
/// # }
/// ```
///
/// Raw records cannot be passed directly to any of the native view constructors.
///
/// ```compile_fail,E0277
/// use otel_arrow_dfe_pdata::{OtapArrowRecords, views::otap::OtapLogsView};
/// let records = OtapArrowRecords::Logs(Default::default());
/// let _ = OtapLogsView::try_from(&records);
/// ```
///
/// ```compile_fail,E0277
/// use otel_arrow_dfe_pdata::{OtapArrowRecords, views::otap::OtapMetricsView};
/// let records = OtapArrowRecords::Metrics(Default::default());
/// let _ = OtapMetricsView::try_from(&records);
/// ```
///
/// ```compile_fail,E0277
/// use otel_arrow_dfe_pdata::{OtapArrowRecords, views::otap::OtapTracesView};
/// let records = OtapArrowRecords::Traces(Default::default());
/// let _ = OtapTracesView::try_from(&records);
/// ```
#[derive(Debug)]
pub struct DecodedOtapArrowRecords<'a>(Cow<'a, OtapArrowRecords>);

impl<'a> TryFrom<Cow<'a, OtapArrowRecords>> for DecodedOtapArrowRecords<'a> {
    type Error = error::Error;

    fn try_from(mut records: Cow<'a, OtapArrowRecords>) -> Result<Self> {
        for &payload in records.allowed_payload_types() {
            if let Some(decoded) = records.decoded_batch_for_view(payload)? {
                records.to_mut().set(payload, decoded)?;
            }
        }
        Ok(Self(records))
    }
}

impl<'a> TryFrom<&'a OtapArrowRecords> for DecodedOtapArrowRecords<'a> {
    type Error = error::Error;

    fn try_from(records: &'a OtapArrowRecords) -> Result<Self> {
        Self::try_from(Cow::Borrowed(records))
    }
}

/// Decodes in place. If a later batch fails, earlier batches remain decoded.
impl<'a> TryFrom<&'a mut OtapArrowRecords> for DecodedOtapArrowRecords<'a> {
    type Error = error::Error;

    fn try_from(records: &'a mut OtapArrowRecords) -> Result<Self> {
        for &payload in records.allowed_payload_types() {
            if let Some(decoded) = records.decoded_batch_for_view(payload)? {
                records.set(payload, decoded)?;
            }
        }
        Ok(Self(Cow::Borrowed(records)))
    }
}

impl AsRef<OtapArrowRecords> for DecodedOtapArrowRecords<'_> {
    fn as_ref(&self) -> &OtapArrowRecords {
        self.0.as_ref()
    }
}

impl OtapArrowRecords {
    // Views need logical IDs, not rewritten metadata on empty batches.
    fn decoded_batch_for_view(&self, payload: ArrowPayloadType) -> Result<Option<RecordBatch>> {
        self.get(payload)
            .filter(|batch| needs_id_decoding(payload, batch))
            .map(|batch| remove_transport_optimized_encodings(payload, batch))
            .transpose()
    }

    /// Set the record batch for the given payload type. The batch is validated
    /// against the OTAP schema spec before storing.
    pub fn set(&mut self, payload_type: ArrowPayloadType, record_batch: RecordBatch) -> Result<()> {
        match self {
            Self::Logs(logs) => logs.set(payload_type, record_batch),
            Self::Metrics(metrics) => metrics.set(payload_type, record_batch),
            Self::Traces(spans) => spans.set(payload_type, record_batch),
        }
    }

    /// Remove the record batch for the given payload type and returns the removed record batch if
    /// it was populated on this OTAP batch.
    ///
    /// If the payload type is not valid for this type of telemetry signal, this returns None
    pub fn remove(&mut self, payload_type: ArrowPayloadType) -> Option<RecordBatch> {
        match self {
            Self::Logs(logs) => logs.remove(payload_type),
            Self::Metrics(metrics) => metrics.remove(payload_type),
            Self::Traces(spans) => spans.remove(payload_type),
        }
    }

    /// Get the record batch for the given payload type, if this payload type was included
    /// in the batch. If the payload type is not valid for this type of telemetry signal, this
    /// also method returns None.
    #[must_use]
    pub fn get(&self, payload_type: ArrowPayloadType) -> Option<&RecordBatch> {
        match self {
            Self::Logs(logs) => logs.get(payload_type),
            Self::Metrics(metrics) => metrics.get(payload_type),
            Self::Traces(spans) => spans.get(payload_type),
        }
    }

    /// Move populated batches from `source` into `self`, overwriting existing batches.
    ///
    /// For each payload type, if `source` contains a batch it is moved into `self`, replacing
    /// any existing batch for that slot. Payload types that are absent in `source` are left
    /// unchanged in `self`.
    pub fn replace_batches_from(&mut self, mut source: Self) -> Result<()> {
        for &payload_type in self.allowed_payload_types() {
            if let Some(batch) = source.remove(payload_type) {
                self.set(payload_type, batch)?;
            }
        }
        Ok(())
    }

    /// Get the list of possible payload types associated with the batch of this type.
    /// Note: It's not guaranteed that this batch will actual contain all these
    /// payload types
    #[must_use]
    pub fn allowed_payload_types(&self) -> &'static [ArrowPayloadType] {
        match self {
            Self::Logs(_) => Logs::allowed_payload_types(),
            Self::Metrics(_) => Metrics::allowed_payload_types(),
            Self::Traces(_) => Traces::allowed_payload_types(),
        }
    }

    /// Deduped Arrow-owned buffer capacity retained by this batch set.
    ///
    /// This is logical retained memory, not RSS: it excludes allocator,
    /// struct, and `Arc` overhead, reports zero for externally owned buffers,
    /// and two separately retained pdatas that share buffers (e.g. split
    /// outputs) each report the full shared allocation. Sums across
    /// independently retained pdatas can therefore exceed process RSS; do not
    /// compare them against RSS or cgroup limits.
    #[must_use]
    pub fn retained_memory_bytes(&self) -> usize {
        let mut seen = memory::CountedAllocations::default();
        self.allowed_payload_types()
            .iter()
            .filter_map(|payload_type| self.get(*payload_type))
            .map(|batch| memory::record_batch_pinned_bytes(batch, &mut seen))
            .sum()
    }

    /// Logical Arrow buffer bytes associated with this batch set.
    ///
    /// This delegates sizing to Arrow's `ArrayData::get_slice_memory_size`.
    pub fn logical_arrow_bytes(&self) -> Result<usize> {
        self.allowed_payload_types()
            .iter()
            .filter_map(|payload_type| self.get(*payload_type))
            .try_fold(0usize, |total, batch| {
                let batch_bytes = memory::record_batch_logical_bytes(batch)
                    .map_err(|source| error::Error::LogicalArrowSize { source })?;
                total
                    .checked_add(batch_bytes)
                    .ok_or_else(|| error::Error::LogicalArrowSize {
                        source: arrow::error::ArrowError::ComputeError(
                            "Integer overflow computing logical Arrow byte size".to_string(),
                        ),
                    })
            })
    }

    /// Get the root payload type for the signal type represented by this OTAP batch
    #[must_use]
    pub fn root_payload_type(&self) -> ArrowPayloadType {
        match self {
            Self::Logs(_) => ArrowPayloadType::Logs,
            Self::Traces(_) => ArrowPayloadType::Spans,
            Self::Metrics(metrics) => {
                if metrics.get(ArrowPayloadType::MultivariateMetrics).is_some() {
                    ArrowPayloadType::MultivariateMetrics
                } else {
                    ArrowPayloadType::UnivariateMetrics
                }
            }
        }
    }

    /// Get the record batch for the signal type represented by this OTAP batch
    #[must_use]
    pub fn root_record_batch(&self) -> Option<&RecordBatch> {
        self.get(self.root_payload_type())
    }

    /// Decode the delta-encoded and quasi-delta encoded IDs & parent IDs
    /// on each Arrow Record Batch contained in this Otap Batch.
    pub fn decode_transport_optimized_ids(&mut self) -> Result<()> {
        match self {
            Self::Logs(_) => Logs::decode_transport_optimized_ids(self),
            Self::Metrics(_) => Metrics::decode_transport_optimized_ids(self),
            Self::Traces(_) => Traces::decode_transport_optimized_ids(self),
        }
    }

    /// Fetch the number of items as defined by the batching system
    #[must_use]
    pub fn num_items(&self) -> usize {
        match self {
            Self::Logs(logs) => logs.num_items(),
            Self::Metrics(metrics) => metrics.num_items(),
            Self::Traces(traces) => traces.num_items(),
        }
    }

    /// The signal type of this data.
    #[must_use]
    const fn signal_type(&self) -> SignalType {
        match self {
            Self::Logs(_) => SignalType::Logs,
            Self::Metrics(_) => SignalType::Metrics,
            Self::Traces(_) => SignalType::Traces,
        }
    }

    /// Apply transport optimized encoding to the underlying record batches. Generally this would
    /// be called before serializing the data into Arrow IPC for transport via gRPC.
    ///
    /// The exact transformations that are applied vary between the payload types contained within
    /// the batch, but generally it involves sorting by various columns whose values are often
    /// repeated, and then adding some form of delta encoding to the ID columns.
    ///
    /// This operation is idempotent and is relatively inexpensive if the data is already optimized
    /// for transport. This means callers can call this if/when they need transport optimized
    /// batches without having to first check if the data is already encoded.
    pub fn encode_transport_optimized(&mut self) -> Result<()> {
        match self {
            Self::Logs(_) => Logs::encode_transport_optimized(self),
            Self::Metrics(_) => Metrics::encode_transport_optimized(self),
            Self::Traces(_) => Traces::encode_transport_optimized(self),
        }
    }
}

impl From<Logs> for OtapArrowRecords {
    fn from(logs: Logs) -> Self {
        Self::Logs(logs)
    }
}

impl From<Metrics> for OtapArrowRecords {
    fn from(metrics: Metrics) -> Self {
        Self::Metrics(metrics)
    }
}

impl From<Traces> for OtapArrowRecords {
    fn from(traces: Traces) -> Self {
        Self::Traces(traces)
    }
}

impl From<Logs> for raw_batch_store::RawLogsStore {
    fn from(logs: Logs) -> Self {
        logs.inner
    }
}

impl From<Metrics> for raw_batch_store::RawMetricsStore {
    fn from(metrics: Metrics) -> Self {
        metrics.inner
    }
}

impl From<Traces> for raw_batch_store::RawTracesStore {
    fn from(traces: Traces) -> Self {
        traces.inner
    }
}

impl TryFrom<OtapArrowRecords> for Logs {
    type Error = error::Error;

    fn try_from(value: OtapArrowRecords) -> Result<Self> {
        match value {
            OtapArrowRecords::Logs(logs) => Ok(logs),
            OtapArrowRecords::Traces(_) => Err(error::Error::UnexpectedSignalType {
                found: SignalType::Traces,
                expected: SignalType::Logs,
            }),
            OtapArrowRecords::Metrics(_) => Err(error::Error::UnexpectedSignalType {
                found: SignalType::Metrics,
                expected: SignalType::Logs,
            }),
        }
    }
}

impl TryFrom<OtapArrowRecords> for Metrics {
    type Error = error::Error;

    fn try_from(value: OtapArrowRecords) -> Result<Self> {
        match value {
            OtapArrowRecords::Metrics(metrics) => Ok(metrics),
            OtapArrowRecords::Logs(_) => Err(error::Error::UnexpectedSignalType {
                found: SignalType::Logs,
                expected: SignalType::Metrics,
            }),
            OtapArrowRecords::Traces(_) => Err(error::Error::UnexpectedSignalType {
                found: SignalType::Traces,
                expected: SignalType::Metrics,
            }),
        }
    }
}

impl TryFrom<OtapArrowRecords> for Traces {
    type Error = error::Error;

    fn try_from(value: OtapArrowRecords) -> Result<Self> {
        match value {
            OtapArrowRecords::Traces(traces) => Ok(traces),
            OtapArrowRecords::Logs(_) => Err(error::Error::UnexpectedSignalType {
                found: SignalType::Logs,
                expected: SignalType::Traces,
            }),
            OtapArrowRecords::Metrics(_) => Err(error::Error::UnexpectedSignalType {
                found: SignalType::Metrics,
                expected: SignalType::Traces,
            }),
        }
    }
}

pub(crate) mod sealed {
    use arrow::array::RecordBatch;

    /// Sealed trait that prevents [`super::OtapBatchStore`] from being
    /// implemented outside of this crate. Also provides mutable slice
    /// access to the underlying batch storage for crate-internal code.
    pub trait OtapBatchStore {
        /// Mutable access to the underlying batch storage as a slice.
        fn batches_mut(&mut self) -> &mut [Option<RecordBatch>];
    }
}

/// The ArrowBatchStore helper trait is used to define a common interface for
/// storing and retrieving Arrow record batches in a type-safe manner. It is
/// implemented by various structs that represent each signal type and provides
/// methods to efficiently set and get record batches.
pub trait OtapBatchStore:
    sealed::OtapBatchStore + Default + Clone + Into<OtapArrowRecords>
{
    /// The number of `RecordBatch`es needed for this kind of telemetry.
    const COUNT: usize;

    /// The signal represented by this type
    const SIGNAL_TYPE: SignalType;

    /// The type of array used to store the record batches.
    type BatchArray;

    /// convert this into a list of batches
    fn into_batches(self) -> Self::BatchArray;

    /// Return a list of the allowed payload types associated with this type of batch
    fn allowed_payload_types() -> &'static [ArrowPayloadType];

    /// Returns the payload type at the given index in [`Self::BatchArray`]
    #[must_use]
    fn payload_type_at_idx(index: usize) -> ArrowPayloadType {
        Self::allowed_payload_types()[index]
    }

    /// Decode the delta-encoded and quasi-delta encoded IDs & parent IDs on each Arrow
    /// Record Batch contained in this Otap Batch
    fn decode_transport_optimized_ids(otap_batch: &mut OtapArrowRecords) -> Result<()>;

    /// Apply transport optimized encoding to all record batches contained within this
    /// implementation of `OtapBatchStore`. The caller is responsible for calling this on
    /// any contained record batches, as well as remapping parent IDs for any parent-child
    /// relationship whose IDs may be changed during encoding.
    fn encode_transport_optimized(otap_batch: &mut OtapArrowRecords) -> Result<()>;

    /// create a new instance of this [`OtapBatchStore`]
    #[must_use]
    fn new() -> Self {
        Self::default()
    }

    /// Set the record batch for the given payload type. The batch is validated
    /// against the OTAP schema spec before storing.
    ///
    /// See [crate::schema::schema::Schema::check_match]
    fn set(&mut self, payload_type: ArrowPayloadType, record_batch: RecordBatch) -> Result<()>;

    /// Remove the record batch for the given payload type
    fn remove(&mut self, payload_type: ArrowPayloadType) -> Option<RecordBatch>;

    /// Get the record batch for the given payload type
    fn get(&self, payload_type: ArrowPayloadType) -> Option<&RecordBatch>;

    /// Get the number of items in the batch. Counts using Otel semantics where logs/traces are
    /// the number log records and spans respectively, whereas for metrics it's the count of
    /// data points.
    fn num_items(&self) -> usize;
}

/// Convert the list of decoded messages into an OtapBatchStore implementation
#[allow(private_bounds)]
pub fn from_record_messages<T: OtapBatchStore>(record_messages: Vec<RecordMessage>) -> Result<T> {
    let mut batch_store = T::new();
    for message in record_messages {
        batch_store.set(message.payload_type, message.record)?;
    }

    Ok(batch_store)
}

use raw_batch_store::POSITION_LOOKUP;

/// Store of record batches for a batch of OTAP logs data.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Logs {
    inner: raw_batch_store::RawLogsStore,
}

impl Logs {
    /// Consume this validated store and return the underlying
    /// [`RawLogsStore`](raw_batch_store::RawLogsStore).
    #[must_use]
    pub fn into_raw(self) -> raw_batch_store::RawLogsStore {
        self.inner
    }
}

impl TryFrom<raw_batch_store::RawLogsStore> for Logs {
    type Error = error::Error;

    fn try_from(raw: raw_batch_store::RawLogsStore) -> Result<Self> {
        validate_raw_batches(&raw, Self::allowed_payload_types())?;
        Ok(Self { inner: raw })
    }
}

impl sealed::OtapBatchStore for Logs {
    fn batches_mut(&mut self) -> &mut [Option<RecordBatch>] {
        self.inner.batches_mut()
    }
}

impl OtapBatchStore for Logs {
    const COUNT: usize = raw_batch_store::LOGS_COUNT;

    const SIGNAL_TYPE: SignalType = SignalType::Logs;

    type BatchArray = [Option<RecordBatch>; Logs::COUNT];

    fn into_batches(self) -> Self::BatchArray {
        self.inner.into_batches()
    }

    fn allowed_payload_types() -> &'static [ArrowPayloadType] {
        &[
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::Logs,
            ArrowPayloadType::LogAttrs,
        ]
    }

    fn decode_transport_optimized_ids(otap_batch: &mut OtapArrowRecords) -> Result<()> {
        for payload_type in Self::allowed_payload_types().iter().copied() {
            if let Some(rb) = otap_batch.get(payload_type) {
                let rb = remove_transport_optimized_encodings(payload_type, rb)?;
                otap_batch.set(payload_type, rb)?;
            }
        }

        Ok(())
    }

    fn encode_transport_optimized(otap_batch: &mut OtapArrowRecords) -> Result<()> {
        // apply encoding to root logs record
        if let Some(rb) = otap_batch.get(ArrowPayloadType::Logs) {
            let (rb, id_remappings) =
                apply_transport_optimized_encodings(&ArrowPayloadType::Logs, rb)?;
            otap_batch.set(ArrowPayloadType::Logs, rb)?;

            // remap any of the child IDs if necessary ...
            if let Some(id_remappings) = id_remappings {
                for id_remapping in id_remappings {
                    let child_payload_type = match id_remapping.column_path {
                        RESOURCE_ID_COL_PATH => ArrowPayloadType::ResourceAttrs,
                        SCOPE_ID_COL_PATH => ArrowPayloadType::ScopeAttrs,
                        consts::ID => ArrowPayloadType::LogAttrs,
                        _ => continue,
                    };
                    if let Some(child_rb) = otap_batch.get(child_payload_type) {
                        let rb = remap_parent_ids(
                            &child_payload_type,
                            child_rb,
                            &id_remapping.remapped_ids,
                        )?;
                        otap_batch.set(child_payload_type, rb)?;
                    }
                }
            }
        }

        // apply any encodings to the child attributes
        for payload_type in [
            ArrowPayloadType::LogAttrs,
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
        ] {
            if let Some(rb) = otap_batch.get(payload_type) {
                let (rb, _) = apply_transport_optimized_encodings(&payload_type, rb)?;
                otap_batch.set(payload_type, rb)?;
            }
        }

        Ok(())
    }

    fn set(&mut self, payload_type: ArrowPayloadType, record_batch: RecordBatch) -> Result<()> {
        validated_set(
            &mut self.inner,
            Self::SIGNAL_TYPE,
            payload_type,
            record_batch,
        )
    }

    fn remove(&mut self, payload_type: ArrowPayloadType) -> Option<RecordBatch> {
        validated_remove(&mut self.inner, payload_type)
    }

    fn get(&self, payload_type: ArrowPayloadType) -> Option<&RecordBatch> {
        self.inner.get(payload_type)
    }

    fn num_items(&self) -> usize {
        num_items(self.inner.batches())
    }
}

/// Validate all present batches in a [`RawBatchStore`](raw_batch_store::RawBatchStore) against the
/// OTAP schema spec.
fn validate_raw_batches<const TYPE_MASK: u64, const COUNT: usize>(
    raw: &raw_batch_store::RawBatchStore<TYPE_MASK, COUNT>,
    allowed_payload_types: &[ArrowPayloadType],
) -> Result<()> {
    for &payload_type in allowed_payload_types {
        if let Some(rb) = raw.get(payload_type) {
            crate::schema::payloads::get(payload_type)
                .check_match(rb)
                .map_err(|source| error::Error::InvalidSchemaForPayload {
                    payload_type,
                    source,
                })?;
        }
    }
    Ok(())
}

/// Validate the payload type and schema, then store the record batch.
/// Shared implementation used by all [`OtapBatchStore::set`] impls.
fn validated_set<const TYPE_MASK: u64, const COUNT: usize>(
    inner: &mut raw_batch_store::RawBatchStore<TYPE_MASK, COUNT>,
    signal_type: SignalType,
    payload_type: ArrowPayloadType,
    record_batch: RecordBatch,
) -> Result<()> {
    if !raw_batch_store::RawBatchStore::<TYPE_MASK, COUNT>::is_valid_type(payload_type) {
        return Err(error::Error::InvalidPayloadTypeForSignal {
            signal: signal_type,
            payload_type,
        });
    }
    crate::schema::payloads::get(payload_type)
        .check_match(&record_batch)
        .map_err(|source| error::Error::InvalidSchemaForPayload {
            payload_type,
            source,
        })?;
    inner.set(payload_type, record_batch);
    Ok(())
}

/// Remove a batch for the given payload type if it is valid for this store.
/// Shared implementation used by all [`OtapBatchStore::remove`] impls.
fn validated_remove<const TYPE_MASK: u64, const COUNT: usize>(
    inner: &mut raw_batch_store::RawBatchStore<TYPE_MASK, COUNT>,
    payload_type: ArrowPayloadType,
) -> Option<RecordBatch> {
    if raw_batch_store::RawBatchStore::<TYPE_MASK, COUNT>::is_valid_type(payload_type) {
        inner.remove(payload_type)
    } else {
        None
    }
}

const DATA_POINTS_TYPES: [ArrowPayloadType; 4] = [
    ArrowPayloadType::NumberDataPoints,
    ArrowPayloadType::SummaryDataPoints,
    ArrowPayloadType::HistogramDataPoints,
    ArrowPayloadType::ExpHistogramDataPoints,
];

/// Fetch the number of items as defined by the batching system
/// TODO [JD] we don't need a unifying function like this once we remove
/// all the usages in to groups.rs. Instead we can have each batch store
/// define these.
#[must_use]
fn num_items(batches: &[Option<RecordBatch>]) -> usize {
    match batches.len() {
        raw_batch_store::LOGS_COUNT => batches[POSITION_LOOKUP[ArrowPayloadType::Logs as usize]]
            .as_ref()
            .map_or(0, |batch| batch.num_rows()),
        raw_batch_store::METRICS_COUNT => DATA_POINTS_TYPES
            .iter()
            .map(|&dpt| {
                batches[POSITION_LOOKUP[dpt as usize]]
                    .as_ref()
                    .map_or(0, |batch| batch.num_rows())
            })
            .sum(),
        raw_batch_store::TRACES_COUNT => batches[POSITION_LOOKUP[ArrowPayloadType::Spans as usize]]
            .as_ref()
            .map_or(0, |batch| batch.num_rows()),
        _ => {
            unreachable!()
        }
    }
}

/// Store of record batches for a batch of OTAP metrics data.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metrics {
    inner: raw_batch_store::RawMetricsStore,
}

impl Metrics {
    /// Consume this validated store and return the underlying
    /// [`RawMetricsStore`](raw_batch_store::RawMetricsStore).
    #[must_use]
    pub fn into_raw(self) -> raw_batch_store::RawMetricsStore {
        self.inner
    }
}

impl TryFrom<raw_batch_store::RawMetricsStore> for Metrics {
    type Error = error::Error;

    fn try_from(raw: raw_batch_store::RawMetricsStore) -> Result<Self> {
        validate_raw_batches(&raw, Self::allowed_payload_types())?;
        Ok(Self { inner: raw })
    }
}

impl sealed::OtapBatchStore for Metrics {
    fn batches_mut(&mut self) -> &mut [Option<RecordBatch>] {
        self.inner.batches_mut()
    }
}

impl OtapBatchStore for Metrics {
    const COUNT: usize = raw_batch_store::METRICS_COUNT;

    const SIGNAL_TYPE: SignalType = SignalType::Metrics;

    type BatchArray = [Option<RecordBatch>; Metrics::COUNT];

    fn into_batches(self) -> Self::BatchArray {
        self.inner.into_batches()
    }

    fn allowed_payload_types() -> &'static [ArrowPayloadType] {
        &[
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::UnivariateMetrics,
            ArrowPayloadType::NumberDataPoints,
            ArrowPayloadType::SummaryDataPoints,
            ArrowPayloadType::HistogramDataPoints,
            ArrowPayloadType::ExpHistogramDataPoints,
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::SummaryDpAttrs,
            ArrowPayloadType::HistogramDpAttrs,
            ArrowPayloadType::ExpHistogramDpAttrs,
            ArrowPayloadType::NumberDpExemplars,
            ArrowPayloadType::HistogramDpExemplars,
            ArrowPayloadType::ExpHistogramDpExemplars,
            ArrowPayloadType::NumberDpExemplarAttrs,
            ArrowPayloadType::HistogramDpExemplarAttrs,
            ArrowPayloadType::ExpHistogramDpExemplarAttrs,
            ArrowPayloadType::MultivariateMetrics,
            ArrowPayloadType::MetricAttrs,
        ]
    }

    fn decode_transport_optimized_ids(otap_batch: &mut OtapArrowRecords) -> Result<()> {
        for payload_type in Self::allowed_payload_types().iter().copied() {
            if let Some(rb) = otap_batch.get(payload_type) {
                let rb = remove_transport_optimized_encodings(payload_type, rb)?;
                otap_batch.set(payload_type, rb)?;
            }
        }

        Ok(())
    }

    fn encode_transport_optimized(otap_batch: &mut OtapArrowRecords) -> Result<()> {
        // TODO handle multi variate metrics
        if let Some(rb) = otap_batch.get(ArrowPayloadType::UnivariateMetrics) {
            let (rb, id_remappings) =
                apply_transport_optimized_encodings(&ArrowPayloadType::UnivariateMetrics, rb)?;
            otap_batch.set(ArrowPayloadType::UnivariateMetrics, rb)?;

            // remap any of the child IDs if necessary ...
            if let Some(id_remappings) = id_remappings {
                for id_remapping in id_remappings {
                    let child_payload_types = match id_remapping.column_path {
                        RESOURCE_ID_COL_PATH => [ArrowPayloadType::ResourceAttrs].as_slice(),
                        SCOPE_ID_COL_PATH => [ArrowPayloadType::ScopeAttrs].as_slice(),
                        consts::ID => [
                            ArrowPayloadType::MetricAttrs,
                            ArrowPayloadType::SummaryDataPoints,
                            ArrowPayloadType::NumberDataPoints,
                            ArrowPayloadType::HistogramDataPoints,
                            ArrowPayloadType::ExpHistogramDataPoints,
                        ]
                        .as_slice(),
                        _ => continue,
                    };
                    for child_payload_type in child_payload_types {
                        if let Some(child_rb) = otap_batch.get(*child_payload_type) {
                            let rb = remap_parent_ids(
                                child_payload_type,
                                child_rb,
                                &id_remapping.remapped_ids,
                            )?;
                            otap_batch.set(*child_payload_type, rb)?;
                        }
                    }
                }
            }
        }

        for (payload_type, child_payload_types) in [
            (
                ArrowPayloadType::SummaryDataPoints,
                [ArrowPayloadType::SummaryDpAttrs].as_slice(),
            ),
            (
                ArrowPayloadType::NumberDataPoints,
                [
                    ArrowPayloadType::NumberDpAttrs,
                    ArrowPayloadType::NumberDpExemplars,
                ]
                .as_slice(),
            ),
            (
                ArrowPayloadType::HistogramDataPoints,
                [
                    ArrowPayloadType::HistogramDpAttrs,
                    ArrowPayloadType::HistogramDpExemplars,
                ]
                .as_slice(),
            ),
            (
                ArrowPayloadType::ExpHistogramDataPoints,
                [
                    ArrowPayloadType::ExpHistogramDpAttrs,
                    ArrowPayloadType::ExpHistogramDpExemplars,
                ]
                .as_slice(),
            ),
        ] {
            let rb = match otap_batch.get(payload_type) {
                Some(rb) => rb,
                None => continue,
            };

            let (rb, id_remappings) = apply_transport_optimized_encodings(&payload_type, rb)?;
            otap_batch.set(payload_type, rb)?;

            let id_remappings = match id_remappings {
                Some(rb) => rb,
                None => continue,
            };

            for id_remapping in id_remappings {
                if id_remapping.column_path != consts::ID {
                    continue;
                }

                for child_payload_type in child_payload_types {
                    if let Some(child_rb) = otap_batch.get(*child_payload_type) {
                        let rb = remap_parent_ids(
                            child_payload_type,
                            child_rb,
                            &id_remapping.remapped_ids,
                        )?;
                        otap_batch.set(*child_payload_type, rb)?;
                    }
                }
            }
        }

        for (payload_type, child_payload_type) in [
            (
                ArrowPayloadType::NumberDpExemplars,
                ArrowPayloadType::NumberDpExemplarAttrs,
            ),
            (
                ArrowPayloadType::HistogramDpExemplars,
                ArrowPayloadType::HistogramDpExemplarAttrs,
            ),
            (
                ArrowPayloadType::ExpHistogramDpExemplars,
                ArrowPayloadType::ExpHistogramDpExemplarAttrs,
            ),
        ] {
            let rb = match otap_batch.get(payload_type) {
                Some(rb) => rb,
                None => continue,
            };

            let (rb, id_remappings) = apply_transport_optimized_encodings(&payload_type, rb)?;
            otap_batch.set(payload_type, rb)?;

            let id_remappings = match id_remappings {
                Some(id_remappings) => id_remappings,
                None => continue,
            };

            for id_remapping in id_remappings {
                if id_remapping.column_path != consts::ID {
                    continue;
                }

                if let Some(child_rb) = otap_batch.get(child_payload_type) {
                    let rb = remap_parent_ids(
                        &child_payload_type,
                        child_rb,
                        &id_remapping.remapped_ids,
                    )?;
                    otap_batch.set(child_payload_type, rb)?;
                }
            }
        }

        for payload_type in [
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::MetricAttrs,
            ArrowPayloadType::SummaryDpAttrs,
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::HistogramDpAttrs,
            ArrowPayloadType::ExpHistogramDpAttrs,
            ArrowPayloadType::NumberDpExemplarAttrs,
            ArrowPayloadType::HistogramDpExemplarAttrs,
            ArrowPayloadType::ExpHistogramDpExemplarAttrs,
        ] {
            if let Some(rb) = otap_batch.get(payload_type) {
                let (rb, _) = apply_transport_optimized_encodings(&payload_type, rb)?;
                otap_batch.set(payload_type, rb)?;
            }
        }

        Ok(())
    }

    fn set(&mut self, payload_type: ArrowPayloadType, record_batch: RecordBatch) -> Result<()> {
        validated_set(
            &mut self.inner,
            Self::SIGNAL_TYPE,
            payload_type,
            record_batch,
        )
    }

    fn remove(&mut self, payload_type: ArrowPayloadType) -> Option<RecordBatch> {
        validated_remove(&mut self.inner, payload_type)
    }

    fn get(&self, payload_type: ArrowPayloadType) -> Option<&RecordBatch> {
        self.inner.get(payload_type)
    }

    fn num_items(&self) -> usize {
        num_items(self.inner.batches())
    }
}

/// Store of record batches for a batch of OTAP traces data.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Traces {
    inner: raw_batch_store::RawTracesStore,
}

impl Traces {
    /// Consume this validated store and return the underlying
    /// [`RawTracesStore`](raw_batch_store::RawTracesStore).
    #[must_use]
    pub fn into_raw(self) -> raw_batch_store::RawTracesStore {
        self.inner
    }
}

impl TryFrom<raw_batch_store::RawTracesStore> for Traces {
    type Error = error::Error;

    fn try_from(raw: raw_batch_store::RawTracesStore) -> Result<Self> {
        validate_raw_batches(&raw, Self::allowed_payload_types())?;
        Ok(Self { inner: raw })
    }
}

impl sealed::OtapBatchStore for Traces {
    fn batches_mut(&mut self) -> &mut [Option<RecordBatch>] {
        self.inner.batches_mut()
    }
}

impl OtapBatchStore for Traces {
    const COUNT: usize = raw_batch_store::TRACES_COUNT;

    const SIGNAL_TYPE: SignalType = SignalType::Traces;

    type BatchArray = [Option<RecordBatch>; Traces::COUNT];

    fn into_batches(self) -> Self::BatchArray {
        self.inner.into_batches()
    }

    fn allowed_payload_types() -> &'static [ArrowPayloadType] {
        &[
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::Spans,
            ArrowPayloadType::SpanAttrs,
            ArrowPayloadType::SpanEvents,
            ArrowPayloadType::SpanLinks,
            ArrowPayloadType::SpanEventAttrs,
            ArrowPayloadType::SpanLinkAttrs,
        ]
    }

    fn decode_transport_optimized_ids(otap_batch: &mut OtapArrowRecords) -> Result<()> {
        for payload_type in Self::allowed_payload_types().iter().copied() {
            if let Some(rb) = otap_batch.get(payload_type) {
                let rb = remove_transport_optimized_encodings(payload_type, rb)?;
                otap_batch.set(payload_type, rb)?;
            }
        }

        Ok(())
    }

    fn encode_transport_optimized(otap_batch: &mut OtapArrowRecords) -> Result<()> {
        if let Some(rb) = otap_batch.get(ArrowPayloadType::Spans) {
            let (rb, id_remappings) =
                apply_transport_optimized_encodings(&ArrowPayloadType::Spans, rb)?;
            otap_batch.set(ArrowPayloadType::Spans, rb)?;

            // remap any of the child IDs if necessary ...
            if let Some(id_remappings) = id_remappings {
                for id_remapping in id_remappings {
                    let child_payload_types = match id_remapping.column_path {
                        RESOURCE_ID_COL_PATH => [ArrowPayloadType::ResourceAttrs].as_slice(),
                        SCOPE_ID_COL_PATH => [ArrowPayloadType::ScopeAttrs].as_slice(),
                        consts::ID => [
                            ArrowPayloadType::SpanAttrs,
                            ArrowPayloadType::SpanEvents,
                            ArrowPayloadType::SpanLinks,
                        ]
                        .as_slice(),
                        _ => continue,
                    };
                    for child_payload_type in child_payload_types {
                        if let Some(child_rb) = otap_batch.get(*child_payload_type) {
                            let rb = remap_parent_ids(
                                child_payload_type,
                                child_rb,
                                &id_remapping.remapped_ids,
                            )?;
                            otap_batch.set(*child_payload_type, rb)?;
                        }
                    }
                }
            }
        }

        for (payload_type, child_payload_type) in [
            (
                ArrowPayloadType::SpanEvents,
                ArrowPayloadType::SpanEventAttrs,
            ),
            (ArrowPayloadType::SpanLinks, ArrowPayloadType::SpanLinkAttrs),
        ] {
            let rb = match otap_batch.get(payload_type) {
                Some(rb) => rb,
                None => continue,
            };
            let (rb, id_remappings) = apply_transport_optimized_encodings(&payload_type, rb)?;
            otap_batch.set(payload_type, rb)?;

            let id_remappings = match id_remappings {
                Some(rb) => rb,
                None => continue,
            };

            for id_remapping in id_remappings {
                if id_remapping.column_path != consts::ID {
                    continue;
                }

                if let Some(child_rb) = otap_batch.get(child_payload_type) {
                    let rb = remap_parent_ids(
                        &child_payload_type,
                        child_rb,
                        &id_remapping.remapped_ids,
                    )?;
                    otap_batch.set(child_payload_type, rb)?;
                }
            }
        }

        for payload_type in [
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::SpanAttrs,
            ArrowPayloadType::SpanEventAttrs,
            ArrowPayloadType::SpanLinkAttrs,
        ] {
            if let Some(rb) = otap_batch.get(payload_type) {
                let (rb, _) = apply_transport_optimized_encodings(&payload_type, rb)?;
                otap_batch.set(payload_type, rb)?;
            }
        }

        Ok(())
    }

    fn set(&mut self, payload_type: ArrowPayloadType, record_batch: RecordBatch) -> Result<()> {
        validated_set(
            &mut self.inner,
            Self::SIGNAL_TYPE,
            payload_type,
            record_batch,
        )
    }

    fn remove(&mut self, payload_type: ArrowPayloadType) -> Option<RecordBatch> {
        validated_remove(&mut self.inner, payload_type)
    }

    fn get(&self, payload_type: ArrowPayloadType) -> Option<&RecordBatch> {
        self.inner.get(payload_type)
    }

    fn num_items(&self) -> usize {
        num_items(self.inner.batches())
    }
}

/// Return the child payload types for the given payload type
/// TODO(JD): This is pretty much made obsolete by payload_relations
#[must_use]
pub const fn child_payload_types(payload_type: ArrowPayloadType) -> &'static [ArrowPayloadType] {
    match payload_type {
        ArrowPayloadType::Logs => &[
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::LogAttrs,
        ],
        ArrowPayloadType::Spans => &[
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::LogAttrs,
            ArrowPayloadType::SpanEvents,
            ArrowPayloadType::SpanLinks,
        ],
        ArrowPayloadType::SpanEvents => &[ArrowPayloadType::SpanEventAttrs],
        ArrowPayloadType::SpanLinks => &[ArrowPayloadType::SpanLinkAttrs],
        ArrowPayloadType::UnivariateMetrics | ArrowPayloadType::MultivariateMetrics => &[
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::MetricAttrs,
            ArrowPayloadType::NumberDataPoints,
            ArrowPayloadType::SummaryDataPoints,
            ArrowPayloadType::HistogramDataPoints,
            ArrowPayloadType::ExpHistogramDataPoints,
        ],
        ArrowPayloadType::NumberDataPoints => &[
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::NumberDpExemplars,
        ],
        ArrowPayloadType::NumberDpExemplars => &[ArrowPayloadType::NumberDpExemplarAttrs],
        ArrowPayloadType::SummaryDataPoints => &[ArrowPayloadType::SummaryDpAttrs],
        ArrowPayloadType::HistogramDataPoints => &[
            ArrowPayloadType::HistogramDpAttrs,
            ArrowPayloadType::HistogramDpExemplars,
        ],
        ArrowPayloadType::HistogramDpExemplars => &[ArrowPayloadType::HistogramDpExemplarAttrs],
        ArrowPayloadType::ExpHistogramDataPoints => &[
            ArrowPayloadType::ExpHistogramDpAttrs,
            ArrowPayloadType::ExpHistogramDpExemplars,
        ],

        ArrowPayloadType::ExpHistogramDpExemplars => {
            &[ArrowPayloadType::ExpHistogramDpExemplarAttrs]
        }
        _ => &[],
    }
}

/// Identifier of the parent of some child payload type
pub enum ParentPayloadType {
    /// The parent is the root payload. E.g. Logs, Spans, Metrics
    Root,
    /// The parent is not the root payload type, it is identified by the value in this variant
    NonRoot(ArrowPayloadType),
}

/// Return the parent payload type for the given child type
#[must_use]
pub const fn parent_payload_type(payload_type: ArrowPayloadType) -> Option<ParentPayloadType> {
    match payload_type {
        ArrowPayloadType::Logs
        | ArrowPayloadType::Spans
        | ArrowPayloadType::UnivariateMetrics
        | ArrowPayloadType::MultivariateMetrics
        | ArrowPayloadType::Unknown => None,
        ArrowPayloadType::ResourceAttrs
        | ArrowPayloadType::ScopeAttrs
        | ArrowPayloadType::LogAttrs
        | ArrowPayloadType::SpanAttrs
        | ArrowPayloadType::MetricAttrs
        | ArrowPayloadType::SpanEvents
        | ArrowPayloadType::SpanLinks
        | ArrowPayloadType::NumberDataPoints
        | ArrowPayloadType::SummaryDataPoints
        | ArrowPayloadType::HistogramDataPoints
        | ArrowPayloadType::ExpHistogramDataPoints => Some(ParentPayloadType::Root),
        ArrowPayloadType::SpanEventAttrs => {
            Some(ParentPayloadType::NonRoot(ArrowPayloadType::SpanEvents))
        }
        ArrowPayloadType::SpanLinkAttrs => {
            Some(ParentPayloadType::NonRoot(ArrowPayloadType::SpanLinks))
        }
        ArrowPayloadType::NumberDpAttrs | ArrowPayloadType::NumberDpExemplars => Some(
            ParentPayloadType::NonRoot(ArrowPayloadType::NumberDataPoints),
        ),
        ArrowPayloadType::NumberDpExemplarAttrs => Some(ParentPayloadType::NonRoot(
            ArrowPayloadType::NumberDpExemplars,
        )),
        ArrowPayloadType::SummaryDpAttrs => Some(ParentPayloadType::NonRoot(
            ArrowPayloadType::SummaryDataPoints,
        )),
        ArrowPayloadType::HistogramDpAttrs | ArrowPayloadType::HistogramDpExemplars => Some(
            ParentPayloadType::NonRoot(ArrowPayloadType::HistogramDataPoints),
        ),
        ArrowPayloadType::HistogramDpExemplarAttrs => Some(ParentPayloadType::NonRoot(
            ArrowPayloadType::HistogramDpExemplars,
        )),
        ArrowPayloadType::ExpHistogramDpAttrs | ArrowPayloadType::ExpHistogramDpExemplars => Some(
            ParentPayloadType::NonRoot(ArrowPayloadType::ExpHistogramDataPoints),
        ),
        ArrowPayloadType::ExpHistogramDpExemplarAttrs => Some(ParentPayloadType::NonRoot(
            ArrowPayloadType::ExpHistogramDpExemplars,
        )),
    }
}

#[cfg(test)]
mod test {
    use crate::schema::UTC_TIME_ZONE;
    use arrow::array::{
        ArrowPrimitiveType, DurationNanosecondArray, FixedSizeBinaryArray, Float64Array,
        Int64Array, RecordBatch, StringArray, StructArray, TimestampNanosecondArray, UInt8Array,
        UInt16Array, UInt32Array,
    };
    use arrow::datatypes::{DataType, Field, Fields, Schema, TimeUnit, UInt16Type, UInt32Type};
    use std::sync::Arc;

    use crate::encode::record::array::{ArrayAppend, PrimitiveArrayBuilder};
    use crate::encode::record::attributes::AttributesRecordBatchBuilderConstructorHelper;
    use crate::otlp::attributes::AttributeValueType;
    use crate::schema::FieldExt;
    use crate::{logs, metrics, record_batch, traces};

    use super::*;

    /// Creates a minimal valid 1-row RecordBatch for the given payload type.
    /// Includes all required columns plus `id` if present in the spec.
    fn minimal_valid_batch(payload_type: ArrowPayloadType) -> RecordBatch {
        testing::complete_batch(
            payload_type,
            RecordBatch::new_empty(Arc::new(Schema::empty())),
        )
    }

    /// helper function for easily constructing a record batch of attributes. In this particular
    /// generated batch, all the types will be string with the same key. The argument is an array
    /// of `(parent_id, attr value)` tuples. It will also set the "encoding" on the field metadata
    /// which makes this useful for generating both test input, and the expected result of
    /// attribute that will be encoded or decoded.
    fn attrs_from_data<T: ArrowPrimitiveType>(
        data: Vec<(T::Native, &'static str)>,
        encoding: &'static str,
    ) -> RecordBatch
    where
        T::Native: AttributesRecordBatchBuilderConstructorHelper,
    {
        let mut parent_id_builder =
            PrimitiveArrayBuilder::<T>::new(T::Native::parent_id_array_options());
        data.iter()
            .map(|d| d.0)
            .for_each(|id| parent_id_builder.append_value(&id));
        let parent_ids = parent_id_builder.finish().unwrap();

        let attr_vals = StringArray::from_iter_values(data.iter().map(|d| d.1));
        let attr_keys = StringArray::from_iter_values(std::iter::repeat_n("a", data.len()));
        let attr_types = UInt8Array::from_iter_values(std::iter::repeat_n(
            AttributeValueType::Str as u8,
            data.len(),
        ));

        let attrs_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, parent_ids.data_type().clone(), false)
                .with_encoding(encoding),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        RecordBatch::try_new(
            attrs_schema,
            vec![
                Arc::new(parent_ids),
                Arc::new(attr_types),
                Arc::new(attr_keys),
                Arc::new(attr_vals),
            ],
        )
        .unwrap()
    }

    /// Scenario: Plain and encoded attributes are supplied through different ownership paths.
    /// Guarantees: Plain borrows stay borrowed, shared inputs stay intact and mutable inputs decode in place.
    #[test]
    fn decoded_records_preserve_ownership_and_only_materialize_encoded_batches() {
        let mut encoded = OtapArrowRecords::Logs(Logs::default());
        let attrs = attrs_from_data::<UInt16Type>(
            vec![(1, "same"), (1, "same")],
            consts::metadata::encodings::QUASI_DELTA,
        );
        encoded
            .set(ArrowPayloadType::LogAttrs, attrs.clone())
            .unwrap();
        let mut plain = encoded.clone();
        plain.decode_transport_optimized_ids().unwrap();
        assert_ne!(plain, encoded);

        let borrowed = DecodedOtapArrowRecords::try_from(&plain).unwrap();
        assert!(std::ptr::eq(borrowed.as_ref(), &plain));
        let decoded = DecodedOtapArrowRecords::try_from(&encoded).unwrap();
        assert!(matches!(decoded.0, Cow::Owned(_)));
        assert_eq!(decoded.as_ref(), &plain);
        assert_eq!(encoded.get(ArrowPayloadType::LogAttrs), Some(&attrs));
        let mut in_place = encoded.clone();
        let decoded = DecodedOtapArrowRecords::try_from(&mut in_place).unwrap();
        assert!(matches!(decoded.0, Cow::Borrowed(_)));
        assert_eq!(in_place, plain);
        for records in [plain.clone(), encoded] {
            let decoded = DecodedOtapArrowRecords::try_from(Cow::Owned(records)).unwrap();
            assert!(matches!(decoded.0, Cow::Owned(_)));
            assert_eq!(decoded.as_ref(), &plain);
        }
    }

    /// Scenario: An encoded attribute batch sits beside plain logs and an empty encoded batch.
    /// Guarantees: Mutable and shared view preparation replace only the nonempty encoded batch.
    #[test]
    fn view_preparation_skips_plain_and_empty_batches() {
        use ArrowPayloadType::{LogAttrs, Logs, ResourceAttrs};
        let mut records = crate::testing::round_trip::to_otap_logs(vec![Default::default()]);
        let attrs = attrs_from_data::<UInt16Type>(
            vec![(1, "same"), (1, "same")],
            consts::metadata::encodings::QUASI_DELTA,
        );
        records.set(ResourceAttrs, attrs.slice(0, 0)).unwrap();
        records.set(LogAttrs, attrs.clone()).unwrap();
        let original = records.clone();
        let shared = DecodedOtapArrowRecords::try_from(&original).unwrap();
        let in_place = DecodedOtapArrowRecords::try_from(&mut records).unwrap();
        for prepared in [shared.as_ref(), in_place.as_ref()] {
            for payload in [Logs, ResourceAttrs] {
                assert!(
                    Arc::ptr_eq(
                        original.get(payload).unwrap().schema_ref(),
                        prepared.get(payload).unwrap().schema_ref(),
                    ),
                    "unexpected rewrite of {payload:?}"
                );
            }
            assert_ne!(prepared.get(LogAttrs), Some(&attrs));
        }
        assert_eq!(shared.as_ref(), in_place.as_ref());
    }

    /// Scenario: Only an empty attribute batch carries encoded IDs.
    /// Guarantees: All three signal views accept the original borrowed records without cloning.
    #[test]
    fn empty_encoded_children_do_not_require_cloning() {
        use crate::views::otap::{OtapLogsView, OtapMetricsView, OtapTracesView};
        let empty = attrs_from_data::<UInt16Type>(vec![], consts::metadata::encodings::QUASI_DELTA);
        for (mut records, payload) in [
            (
                OtapArrowRecords::Logs(Logs::default()),
                ArrowPayloadType::LogAttrs,
            ),
            (
                OtapArrowRecords::Metrics(Metrics::default()),
                ArrowPayloadType::MetricAttrs,
            ),
            (
                OtapArrowRecords::Traces(Traces::default()),
                ArrowPayloadType::SpanAttrs,
            ),
        ] {
            records.set(payload, empty.clone()).unwrap();
            let decoded = DecodedOtapArrowRecords::try_from(&records).unwrap();
            assert!(std::ptr::eq(decoded.as_ref(), &records));
            match records {
                OtapArrowRecords::Logs(_) => {
                    let _ = OtapLogsView::try_from(&decoded).unwrap();
                }
                OtapArrowRecords::Metrics(_) => {
                    let _ = OtapMetricsView::try_from(&decoded).unwrap();
                }
                OtapArrowRecords::Traces(_) => {
                    let _ = OtapTracesView::try_from(&decoded).unwrap();
                }
            }
        }
    }

    #[test]
    fn test_logs_num_items() {
        let store: Logs = logs!((Logs, ("id", UInt16, vec![1u16, 2, 3, 4])));
        let otap_batch: OtapArrowRecords = store.into();
        assert_eq!(otap_batch.num_items(), 4);
    }

    #[test]
    fn test_traces_num_items() {
        let store: Traces = traces!((Spans, ("id", UInt16, vec![1u16, 2, 3, 4])));
        let otap_batch: OtapArrowRecords = store.into();
        assert_eq!(otap_batch.num_items(), 4);
    }

    #[test]
    fn test_metrics_num_items() {
        let store: Metrics = metrics!(
            (UnivariateMetrics, ("id", UInt16, vec![1u16, 2, 3, 4])),
            (
                NumberDataPoints,
                ("id", UInt32, vec![1u32, 2, 3]),
                ("parent_id", UInt16, vec![1u16, 1, 1])
            ),
            (
                SummaryDataPoints,
                ("id", UInt32, vec![1u32, 2, 3]),
                ("parent_id", UInt16, vec![1u16, 1, 1])
            ),
            (
                HistogramDataPoints,
                ("id", UInt32, vec![1u32, 2, 3, 7, 8]),
                ("parent_id", UInt16, vec![1u16, 1, 1, 1, 1])
            ),
            (
                ExpHistogramDataPoints,
                ("id", UInt32, vec![2u32, 3]),
                ("parent_id", UInt16, vec![1u16, 1])
            ),
        );
        let otap_batch: OtapArrowRecords = store.into();
        assert_eq!(otap_batch.num_items(), 13);
    }

    #[test]
    fn test_multivariate_metrics_child_types() {
        let multivariate_types = child_payload_types(ArrowPayloadType::MultivariateMetrics);
        let univariate_types = child_payload_types(ArrowPayloadType::UnivariateMetrics);
        assert_eq!(multivariate_types, univariate_types)
    }

    #[test]
    fn test_log_getset() {
        let mut otap_batch = OtapArrowRecords::Logs(Logs::new());

        // assert everything is null to begin with
        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::Logs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_none());

        // assert it does not panic or anything if try to get an invalid type
        assert!(otap_batch.get(ArrowPayloadType::Unknown).is_none());
        assert!(
            otap_batch
                .get(ArrowPayloadType::MultivariateMetrics)
                .is_none()
        );

        // setting an invalid payload type for this store should return an error
        assert!(
            otap_batch
                .set(
                    ArrowPayloadType::Spans,
                    minimal_valid_batch(ArrowPayloadType::Spans)
                )
                .is_err()
        );

        // add some batches and assert everything is correct
        otap_batch
            .set(
                ArrowPayloadType::Logs,
                minimal_valid_batch(ArrowPayloadType::Logs),
            )
            .unwrap();
        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::Logs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_none());

        otap_batch
            .set(
                ArrowPayloadType::LogAttrs,
                minimal_valid_batch(ArrowPayloadType::LogAttrs),
            )
            .unwrap();
        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::Logs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_some());

        otap_batch
            .set(
                ArrowPayloadType::ResourceAttrs,
                minimal_valid_batch(ArrowPayloadType::ResourceAttrs),
            )
            .unwrap();
        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::Logs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_some());

        otap_batch
            .set(
                ArrowPayloadType::ScopeAttrs,
                minimal_valid_batch(ArrowPayloadType::ScopeAttrs),
            )
            .unwrap();
        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::Logs).is_some());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_some());
    }

    #[test]
    fn test_metrics_getset() {
        let mut otap_batch = OtapArrowRecords::Metrics(Metrics::new());

        for payload_type in Metrics::allowed_payload_types() {
            assert!(otap_batch.get(*payload_type).is_none());
            otap_batch
                .set(*payload_type, minimal_valid_batch(*payload_type))
                .unwrap();
            assert!(
                otap_batch.get(*payload_type).is_some(),
                "Failed for type: {payload_type:?}"
            );
        }
    }

    #[test]
    fn test_traces_getset() {
        let mut otap_batch = OtapArrowRecords::Traces(Traces::new());

        for payload_type in Traces::allowed_payload_types() {
            assert!(otap_batch.get(*payload_type).is_none());
            otap_batch
                .set(*payload_type, minimal_valid_batch(*payload_type))
                .unwrap();
            assert!(
                otap_batch.get(*payload_type).is_some(),
                "Failed for type: {payload_type:?}"
            );
        }
    }

    // These wire-format fixtures omit column encoding metadata. The wrapper
    // must treat the IDs as encoded, just like the explicit decoder does.
    fn decode_and_check_unmarked_ids(records: &mut OtapArrowRecords) {
        let encoded = records.clone();
        let prepared = DecodedOtapArrowRecords::try_from(&encoded).unwrap();
        records.decode_transport_optimized_ids().unwrap();
        assert_ne!(&encoded, records);
        assert_eq!(prepared.as_ref(), records);
    }

    #[test]
    fn test_log_decode_transport_optimized_ids() {
        let struct_fields = Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]);
        let logs_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, true),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(struct_fields.clone()),
                    true,
                ),
                Field::new(consts::SCOPE, DataType::Struct(struct_fields.clone()), true),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter(vec![Some(1), Some(1), None])),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(0),
                        Some(1),
                        Some(1),
                    ]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(1),
                        Some(0),
                        Some(1),
                    ]))],
                    None,
                )),
            ],
        )
        .unwrap();

        let attrs_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(
                    (0..4).map(|_| AttributeValueType::Str as u8),
                )),
                Arc::new(StringArray::from_iter_values((0..4).map(|_| "attr1"))),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "b", "b"])),
            ],
        )
        .unwrap();

        let mut batch = OtapArrowRecords::Logs(Logs::default());
        batch.set(ArrowPayloadType::Logs, logs_rb).unwrap();
        batch
            .set(ArrowPayloadType::LogAttrs, attrs_rb.clone())
            .unwrap();
        batch
            .set(ArrowPayloadType::ResourceAttrs, attrs_rb.clone())
            .unwrap();
        batch
            .set(ArrowPayloadType::ScopeAttrs, attrs_rb.clone())
            .unwrap();

        decode_and_check_unmarked_ids(&mut batch);

        let expected_struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
        ]);
        let expected_logs_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(expected_struct_fields.clone()),
                    true,
                ),
                Field::new(
                    consts::SCOPE,
                    DataType::Struct(expected_struct_fields.clone()),
                    true,
                ),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter(vec![Some(1), Some(2), None])),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(0),
                        Some(1),
                        Some(2),
                    ]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(1),
                        Some(1),
                        Some(2),
                    ]))],
                    None,
                )),
            ],
        )
        .unwrap();
        let logs_rb = batch.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(logs_rb, &expected_logs_rb);

        // check the attributes IDs
        for payload_type in [
            ArrowPayloadType::LogAttrs,
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
        ] {
            let attrs_rb = batch.get(payload_type).unwrap();
            let attrs_parent_ids = attrs_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt16Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected, attrs_parent_ids);
        }
    }

    #[test]
    fn test_logs_encode_transport_optimized_ids() {
        let struct_fields: Fields =
            vec![Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding()].into();

        let logs_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
            Field::new(
                consts::RESOURCE,
                DataType::Struct(struct_fields.clone()),
                true,
            ),
            Field::new(consts::SCOPE, DataType::Struct(struct_fields.clone()), true),
            Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), true),
        ]));

        // This data is meant to represent a batch of logs that will be sorted, and will need to
        // have the ID column remapped because it is no longer in an ascending order and so cannot
        // be delta encoded into an unsigned int type.
        //
        // To help make sense of the expected results below, note that it will be sorted by
        // (resource.id, scope.id, trace_id).
        // So 'logs_data', below, is effectively just a shuffled version of the following:
        // (0, 0, 0, 1),
        // (0, 0, 1, 2),
        // (0, 2, 2, 3),
        // (0, 2, 3, 7),
        // (1, 1, 4, 5),
        // (1, 1, 5, 6),
        // (1, 3, 6, 4),
        // (1, 3, 7, 0),
        //
        // We can then deduce how the IDs need to be remapped so they're increasing so as not to
        // have any negative deltas:
        //
        //  data:          log_id:    scope_id:
        // --------------|----------|----------
        // (0, 0, 0, 0),    1 -> 0    0 = same
        // (0, 0, 1, 1),    2 -> 1
        // (0, 1, 2, 2),    3 -> 2    2 -> 1
        // (0, 1, 3, 3),    7 -> 3
        // (1, 2, 4, 4),    5 -> 6    1 -> 2
        // (1, 2, 5, 5),    6 -> 5
        // (1, 3, 6, 6),    4 -> 6    3 = same
        // (1, 3, 7, 7),    0 -> 7
        //
        // Also note that there's no remapping of the resource IDs because it is the primary column
        // we sort by, so it will always be increasing after sorting.
        //
        let logs_data = [
            (1, 3, 6, 4),
            (0, 2, 2, 3),
            (0, 0, 1, 2),
            (0, 2, 3, 7),
            (1, 1, 5, 6),
            (1, 1, 4, 5),
            (0, 0, 0, 1),
            (1, 3, 7, 0),
        ];
        let resource_ids = UInt16Array::from_iter_values(logs_data.iter().map(|d| d.0));
        let scope_ids = UInt16Array::from_iter_values(logs_data.iter().map(|d| d.1));
        let trace_ids =
            FixedSizeBinaryArray::try_from_iter(logs_data.iter().map(|d| u128::to_be_bytes(d.2)))
                .unwrap();
        let log_ids = UInt16Array::from_iter_values(logs_data.iter().map(|d| d.3));

        let logs_rb = RecordBatch::try_new(
            logs_schema.clone(),
            vec![
                Arc::new(log_ids),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(resource_ids)],
                    None,
                )),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(scope_ids)],
                    None,
                )),
                Arc::new(trace_ids),
            ],
        )
        .unwrap();

        let log_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (2, "a"),
                (1, "c"),
                (2, "c"),
                (5, "c"),
                (7, "c"),
                (2, "b"),
                (4, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let scope_attrs = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (1, "b"),
                (2, "a"),
                (2, "c"),
                (0, "a"),
                (3, "a"),
                (3, "b"),
                (1, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let resource_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (0, "a"),
                (1, "c"),
                (0, "c"),
                (1, "b"),
                (1, "c"),
                (0, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let mut batch = OtapArrowRecords::Logs(Logs::default());
        batch.set(ArrowPayloadType::Logs, logs_rb).unwrap();
        batch.set(ArrowPayloadType::LogAttrs, log_attrs_rb).unwrap();
        batch
            .set(ArrowPayloadType::ScopeAttrs, scope_attrs)
            .unwrap();
        batch
            .set(ArrowPayloadType::ResourceAttrs, resource_attrs_rb)
            .unwrap();

        batch.encode_transport_optimized().unwrap();

        let expected_struct_fields: Fields = vec![
            Field::new(consts::ID, DataType::UInt16, false)
                .with_encoding(consts::metadata::encodings::DELTA),
        ]
        .into();
        let expected_logs_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true)
                .with_encoding(consts::metadata::encodings::DELTA),
            Field::new(
                consts::RESOURCE,
                DataType::Struct(expected_struct_fields.clone()),
                true,
            ),
            Field::new(
                consts::SCOPE,
                DataType::Struct(expected_struct_fields.clone()),
                true,
            ),
            Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), true),
        ]));

        let expected_logs_data = [
            (0, 0, 0, 0),
            (0, 0, 1, 1),
            (0, 1, 2, 1),
            (0, 0, 3, 1),
            (1, 1, 4, 1),
            (0, 0, 5, 1),
            (0, 1, 6, 1),
            (0, 0, 7, 1),
        ];

        let resource_ids = UInt16Array::from_iter_values(expected_logs_data.iter().map(|d| d.0));
        let scope_ids = UInt16Array::from_iter_values(expected_logs_data.iter().map(|d| d.1));
        let trace_ids = FixedSizeBinaryArray::try_from_iter(
            expected_logs_data.iter().map(|d| u128::to_be_bytes(d.2)),
        )
        .unwrap();
        let log_ids = UInt16Array::from_iter_values(expected_logs_data.iter().map(|d| d.3));

        let expected_logs_rb = RecordBatch::try_new(
            expected_logs_schema,
            vec![
                Arc::new(log_ids),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(resource_ids)],
                    None,
                )),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(scope_ids)],
                    None,
                )),
                Arc::new(trace_ids),
            ],
        )
        .unwrap();

        let result_logs_rb = batch.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(result_logs_rb, &expected_logs_rb);

        // expected logs_attr is calculated like - Note after remapping IDs, the attribute record
        // batches get sorted by:
        // (type, key, value, parent_id)
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 1 --> 0, "a" --> 0
        // 2 --> 1, "a" --> 1
        // 2 --> 1, "b" --> 1
        // 4 --> 6, "b" --> 5
        // 1 --> 0, "c" --> 0
        // 2 --> 1, "c" --> 1
        // 7 --> 3, "c" --> 2
        // 5 --> 4, "c" --> 1

        let expected_log_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (1, "b"),
                (5, "b"),
                (0, "c"),
                (1, "c"),
                (2, "c"),
                (1, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_log_attrs_rb = batch.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(result_log_attrs_rb, &expected_log_attrs_rb);

        // expected scope attrs
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 0 -> 0, "a" -> 0
        // 2 -> 1, "a" -> 1
        // 1 -> 2, "a" -> 1
        // 3 -> 3, "a" -> 1
        // 1 -> 2, "b" -> 2
        // 1 -> 2, "b" -> 0
        // 3 -> 3, "b" -> 1
        // 2 -> 1, "c" -> 1
        let expected_scope_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (1, "a"),
                (1, "a"),
                (2, "b"),
                (0, "b"),
                (1, "b"),
                (1, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_scope_attrs_rb = batch.get(ArrowPayloadType::ScopeAttrs).unwrap();
        assert_eq!(result_scope_attrs_rb, &expected_scope_attrs_rb);

        // expected resource attrs
        //
        // note that because the record batch gets sorted by resource ID as the primary sort column
        // that there are no remapped IDs, so this is just the original resource attribute batch
        // sorted
        //
        // parent_id, val -> quasi-delta parent ID
        // 0, a -> 0
        // 1, a -> 1
        // 0, b -> 0
        // 1, b -> 1
        // 0, c -> 0
        // 1, c -> 1
        // 1, c -> 0
        //
        let expected_resource_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (0, "b"),
                (1, "b"),
                (0, "c"),
                (1, "c"),
                (0, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_resource_attrs_rb = batch.get(ArrowPayloadType::ResourceAttrs).unwrap();
        assert_eq!(result_resource_attrs_rb, &expected_resource_attrs_rb);
    }

    #[test]
    fn test_metrics_decode_transport_optimized_ids() {
        let struct_fields = Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]);
        let metrics_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, false),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(struct_fields.clone()),
                    true,
                ),
                Field::new(consts::SCOPE, DataType::Struct(struct_fields.clone()), true),
                Field::new(consts::METRIC_TYPE, DataType::UInt8, false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1])),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(0),
                        Some(1),
                        Some(1),
                    ]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(1),
                        Some(0),
                        Some(1),
                    ]))],
                    None,
                )),
                Arc::new(UInt8Array::from_iter_values([0, 0, 0])),
                Arc::new(StringArray::from_iter_values(["", "", ""])),
            ],
        )
        .unwrap();

        let attrs_16_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(
                    (0..4).map(|_| AttributeValueType::Str as u8),
                )),
                Arc::new(StringArray::from_iter_values((0..4).map(|_| "attr1"))),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "b", "b"])),
            ],
        )
        .unwrap();

        let data_points_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true),
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(
                    consts::TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter(vec![
                    Some(1),
                    Some(1),
                    None,
                    Some(1),
                ])),
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values([0i64, 0, 0, 0])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        let attrs_32_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(
                    (0..4).map(|_| AttributeValueType::Str as u8),
                )),
                Arc::new(StringArray::from_iter_values((0..4).map(|_| "attr1"))),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "b", "b"])),
            ],
        )
        .unwrap();

        let exemplar_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true),
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::INT_VALUE, DataType::Int64, true),
                Field::new(
                    consts::TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter(vec![
                    Some(1),
                    Some(1),
                    None,
                    Some(1),
                ])),
                Arc::new(UInt32Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(Int64Array::from_iter_values(vec![1, 1, 2, 2])),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values([0i64, 0, 0, 0])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        let mut otap_batch = OtapArrowRecords::Metrics(Metrics::default());
        otap_batch
            .set(ArrowPayloadType::UnivariateMetrics, metrics_rb)
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::ResourceAttrs, attrs_16_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::ScopeAttrs, attrs_16_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::NumberDataPoints, data_points_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::NumberDpAttrs, attrs_32_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::NumberDpExemplars, exemplar_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::NumberDpExemplarAttrs, attrs_32_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::SummaryDataPoints, data_points_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::SummaryDpAttrs, attrs_32_rb.clone())
            .unwrap();
        otap_batch
            .set(
                ArrowPayloadType::HistogramDataPoints,
                data_points_rb.clone(),
            )
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::HistogramDpAttrs, attrs_32_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::HistogramDpExemplars, exemplar_rb.clone())
            .unwrap();
        otap_batch
            .set(
                ArrowPayloadType::HistogramDpExemplarAttrs,
                attrs_32_rb.clone(),
            )
            .unwrap();
        otap_batch
            .set(
                ArrowPayloadType::ExpHistogramDataPoints,
                data_points_rb.clone(),
            )
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::ExpHistogramDpAttrs, attrs_32_rb.clone())
            .unwrap();
        otap_batch
            .set(
                ArrowPayloadType::ExpHistogramDpExemplars,
                exemplar_rb.clone(),
            )
            .unwrap();
        otap_batch
            .set(
                ArrowPayloadType::ExpHistogramDpExemplarAttrs,
                attrs_32_rb.clone(),
            )
            .unwrap();

        decode_and_check_unmarked_ids(&mut otap_batch);

        let expected_struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
        ]);
        let expected_metrics_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(expected_struct_fields.clone()),
                    true,
                ),
                Field::new(
                    consts::SCOPE,
                    DataType::Struct(expected_struct_fields.clone()),
                    true,
                ),
                Field::new(consts::METRIC_TYPE, DataType::UInt8, false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 3])),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(0),
                        Some(1),
                        Some(2),
                    ]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(1),
                        Some(1),
                        Some(2),
                    ]))],
                    None,
                )),
                Arc::new(UInt8Array::from_iter_values([0, 0, 0])),
                Arc::new(StringArray::from_iter_values(["", "", ""])),
            ],
        )
        .unwrap();
        let metrics_rb = otap_batch.get(ArrowPayloadType::UnivariateMetrics).unwrap();
        assert_eq!(metrics_rb, &expected_metrics_rb);

        // check the attributes parent IDs
        for payload_type in [
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
        ] {
            let attrs_rb = otap_batch.get(payload_type).unwrap();
            let attrs_parent_ids = attrs_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt16Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected, attrs_parent_ids);
        }

        for payload_type in [
            ArrowPayloadType::NumberDataPoints,
            ArrowPayloadType::SummaryDataPoints,
            ArrowPayloadType::HistogramDataPoints,
            ArrowPayloadType::ExpHistogramDataPoints,
        ] {
            let data_points_rb = otap_batch.get(payload_type).unwrap();
            let data_points_parent_ids = data_points_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt16Array::from_iter_values(vec![1, 2, 3, 4]);
            assert_eq!(&expected, data_points_parent_ids);

            // check the data points IDs
            let data_points_ids = data_points_rb
                .column_by_name(consts::ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt32Array::from_iter(vec![Some(1), Some(2), None, Some(3)]);
            assert_eq!(&expected, data_points_ids);
        }

        // check data point attributes
        for payload_type in [
            ArrowPayloadType::HistogramDpAttrs,
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::SummaryDpAttrs,
            ArrowPayloadType::ExpHistogramDpAttrs,
            ArrowPayloadType::HistogramDpExemplarAttrs,
            ArrowPayloadType::NumberDpExemplarAttrs,
            ArrowPayloadType::ExpHistogramDpExemplarAttrs,
        ] {
            let attrs_rb = otap_batch.get(payload_type).unwrap();
            let attrs_parent_ids = attrs_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt32Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected, attrs_parent_ids);
        }

        for payload_type in [
            ArrowPayloadType::NumberDpExemplars,
            ArrowPayloadType::HistogramDpExemplars,
            ArrowPayloadType::ExpHistogramDpExemplars,
        ] {
            let exemplar_rb = otap_batch.get(payload_type).unwrap();
            let exemplar_parent_ids = exemplar_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt32Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected, exemplar_parent_ids);

            // check the exemplar IDs
            let exemplar_ids = exemplar_rb
                .column_by_name(consts::ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt32Array::from_iter(vec![Some(1), Some(2), None, Some(3)]);
            assert_eq!(&expected, exemplar_ids);
        }
    }

    #[test]
    fn test_trace_decode_transport_optimized_ids() {
        let struct_fields = Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]);
        let spans_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, true),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(struct_fields.clone()),
                    true,
                ),
                Field::new(consts::SCOPE, DataType::Struct(struct_fields.clone()), true),
                Field::new(
                    consts::START_TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    consts::DURATION_TIME_UNIX_NANO,
                    DataType::Duration(TimeUnit::Nanosecond),
                    false,
                ),
                Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), false),
                Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter(vec![Some(1), Some(1), None])),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(0),
                        Some(1),
                        Some(1),
                    ]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(1),
                        Some(0),
                        Some(1),
                    ]))],
                    None,
                )),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values([0i64, 0, 0])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(DurationNanosecondArray::from_iter_values([0i64, 0, 0])),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 16], [0u8; 16], [0u8; 16]].into_iter(),
                    )
                    .unwrap(),
                ),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 8], [0u8; 8], [0u8; 8]].into_iter(),
                    )
                    .unwrap(),
                ),
                Arc::new(StringArray::from_iter_values(["", "", ""])),
            ],
        )
        .unwrap();

        let attrs_16_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(
                    (0..4).map(|_| AttributeValueType::Str as u8),
                )),
                Arc::new(StringArray::from_iter_values((0..4).map(|_| "attr1"))),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "b", "b"])),
            ],
        )
        .unwrap();

        let events_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true),
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::NAME, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter(vec![
                    Some(1),
                    Some(1),
                    None,
                    Some(1),
                ])),
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "b", "b"])),
            ],
        )
        .unwrap();

        let links_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true),
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), true),
                Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter(vec![
                    Some(1),
                    Some(1),
                    None,
                    Some(1),
                ])),
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![
                            (0u8..16u8).collect::<Vec<u8>>(),
                            (0u8..16u8).collect::<Vec<u8>>(),
                            (16u8..32u8).collect::<Vec<u8>>(),
                            (16u8..32u8).collect::<Vec<u8>>(),
                        ]
                        .into_iter(),
                    )
                    .unwrap(),
                ),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 8], [0u8; 8], [0u8; 8], [0u8; 8]].into_iter(),
                    )
                    .unwrap(),
                ),
            ],
        )
        .unwrap();

        let attrs_32_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter_values(vec![1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(
                    (0..4).map(|_| AttributeValueType::Str as u8),
                )),
                Arc::new(StringArray::from_iter_values((0..4).map(|_| "attr1"))),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "b", "b"])),
            ],
        )
        .unwrap();

        let mut otap_batch = OtapArrowRecords::Traces(Traces::default());
        otap_batch.set(ArrowPayloadType::Spans, spans_rb).unwrap();
        otap_batch
            .set(ArrowPayloadType::SpanAttrs, attrs_16_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::ResourceAttrs, attrs_16_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::ScopeAttrs, attrs_16_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::SpanEvents, events_rb)
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::SpanLinks, links_rb)
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::SpanEventAttrs, attrs_32_rb.clone())
            .unwrap();
        otap_batch
            .set(ArrowPayloadType::SpanLinkAttrs, attrs_32_rb.clone())
            .unwrap();

        decode_and_check_unmarked_ids(&mut otap_batch);

        let expected_struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
        ]);
        let expected_spans_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(expected_struct_fields.clone()),
                    true,
                ),
                Field::new(
                    consts::SCOPE,
                    DataType::Struct(expected_struct_fields.clone()),
                    true,
                ),
                Field::new(
                    consts::START_TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    consts::DURATION_TIME_UNIX_NANO,
                    DataType::Duration(TimeUnit::Nanosecond),
                    false,
                ),
                Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), false),
                Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter(vec![Some(1), Some(2), None])),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(0),
                        Some(1),
                        Some(2),
                    ]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(UInt16Array::from_iter(vec![
                        Some(1),
                        Some(1),
                        Some(2),
                    ]))],
                    None,
                )),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values([0i64, 0, 0])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(DurationNanosecondArray::from_iter_values([0i64, 0, 0])),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 16], [0u8; 16], [0u8; 16]].into_iter(),
                    )
                    .unwrap(),
                ),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 8], [0u8; 8], [0u8; 8]].into_iter(),
                    )
                    .unwrap(),
                ),
                Arc::new(StringArray::from_iter_values(["", "", ""])),
            ],
        )
        .unwrap();
        let spans_rb = otap_batch.get(ArrowPayloadType::Spans).unwrap();
        assert_eq!(spans_rb, &expected_spans_rb);

        // check the attributes parent IDs
        for payload_type in [
            ArrowPayloadType::SpanAttrs,
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
        ] {
            let attrs_rb = otap_batch.get(payload_type).unwrap();
            let attrs_parent_ids = attrs_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt16Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected, attrs_parent_ids);
        }

        // check links & events
        for payload_type in [ArrowPayloadType::SpanEvents, ArrowPayloadType::SpanLinks] {
            let rb = otap_batch.get(payload_type).unwrap();
            let ids = rb
                .column_by_name(consts::ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected_ids = UInt32Array::from_iter(vec![Some(1), Some(2), None, Some(3)]);
            assert_eq!(&expected_ids, ids);

            let parent_ids = rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected_parent_ids = UInt16Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected_parent_ids, parent_ids);
        }
        // check event & link attrs parent ids
        for payload_type in [
            ArrowPayloadType::SpanEventAttrs,
            ArrowPayloadType::SpanLinkAttrs,
        ] {
            let attrs_rb = otap_batch.get(payload_type).unwrap();
            let attrs_parent_ids = attrs_rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref()
                .unwrap();
            let expected = UInt32Array::from_iter_values(vec![1, 2, 1, 2]);
            assert_eq!(&expected, attrs_parent_ids);
        }
    }

    #[test]
    fn test_trace_encode_transport_optimized_ids() {
        let struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        ]);

        let spans_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
            Field::new(
                consts::RESOURCE,
                DataType::Struct(struct_fields.clone()),
                true,
            ),
            Field::new(consts::SCOPE, DataType::Struct(struct_fields.clone()), true),
            Field::new(consts::NAME, DataType::Utf8, true),
            Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), true),
            Field::new(
                consts::START_TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
            Field::new(
                consts::DURATION_TIME_UNIX_NANO,
                DataType::Duration(TimeUnit::Nanosecond),
                false,
            ),
            Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
        ]));

        // This data is meant to represent a batch of spans that will be sorted, and will need to
        // have the ID column remapped because it is no longer in an ascending order and so cannot
        // be delta encoded into an unsigned int type.
        //
        // To help make sense of the expected results below, note that it will be sorted by
        // (resource.id, scope.id, name, trace_id).
        // So 'spans_data', below, is effectively just a shuffled version of the following:
        // (0, 0, "a", 0, 9),
        // (0, 0, "a", 1, 5),
        // (0, 0, "b", 0, 1),
        // (0, 0, "b", 1, 3),
        // (0, 2, "a", 0, 0),
        // (0, 2, "a", 1, 7),
        // (0, 2, "b", 0, 4),
        // (0, 2, "b", 1, 2),
        // (1, 1, "a", 0, 6),
        // (1, 3, "a", 0, 8),
        //
        // We can deduce how the IDs need to be remapped so they're in increasing order so as not to
        // have any negative deltas:
        //
        //  data:                 id:   scope_id:
        // -------------------|--------|-----------
        // (0, 0, "a", 0, 0),   9 -> 0    0 = same
        // (0, 0, "a", 1, 1),   5 -> 1
        // (0, 0, "b", 0, 2),   1 -> 2
        // (0, 0, "b", 1, 3),   3 -> 3
        // (0, 1, "a", 0, 4),   0 -> 4    2 -> 1
        // (0, 1, "a", 1, 5),   7 -> 5
        // (0, 1, "b", 0, 6),   4 -> 6
        // (0, 1, "b", 1, 7),   2 -> 7
        // (1, 2, "a", 0, 8),   6 -> 8    1 -> 2
        // (1, 3, "a", 0, 9),   8 -> 9    3 = same
        //
        // Also note that there's no remapping of the resource IDs because it is the primary column
        // we sort by, so it will always be increasing after sorting.
        let spans_data = vec![
            (0, 0, "a", 0, 9),
            (0, 0, "a", 1, 5),
            (0, 0, "b", 0, 1),
            (0, 0, "b", 1, 3),
            (0, 2, "a", 0, 0),
            (0, 2, "a", 1, 7),
            (0, 2, "b", 0, 4),
            (0, 2, "b", 1, 2),
            (1, 1, "a", 0, 6),
            (1, 3, "a", 0, 8),
        ];

        let resource_ids = UInt16Array::from_iter_values(spans_data.iter().map(|d| d.0));
        let scope_ids = UInt16Array::from_iter_values(spans_data.iter().map(|d| d.1));
        let span_names = StringArray::from_iter_values(spans_data.iter().map(|d| d.2));
        let trace_ids =
            FixedSizeBinaryArray::try_from_iter(spans_data.iter().map(|d| u128::to_be_bytes(d.3)))
                .unwrap();
        let ids = UInt16Array::from_iter_values(spans_data.iter().map(|d| d.4));

        let spans_rb = RecordBatch::try_new(
            spans_schema.clone(),
            vec![
                Arc::new(ids),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(resource_ids)],
                    None,
                )),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(scope_ids)],
                    None,
                )),
                Arc::new(span_names),
                Arc::new(trace_ids),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0i64; 10])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(DurationNanosecondArray::from_iter_values(vec![0i64; 10])),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(vec![[0u8; 8]; 10].into_iter()).unwrap(),
                ),
            ],
        )
        .unwrap();

        let span_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (2, "a"),
                (1, "c"),
                (2, "c"),
                (5, "c"),
                (7, "c"),
                (2, "b"),
                (4, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let scope_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (1, "b"),
                (2, "a"),
                (2, "c"),
                (0, "a"),
                (3, "a"),
                (3, "b"),
                (1, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let resource_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (0, "a"),
                (1, "c"),
                (0, "c"),
                (1, "b"),
                (1, "c"),
                (0, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let span_event_data = [
            (0, 1, "b"),
            (2, 2, "d"),
            (1, 3, "c"),
            (3, 5, "a"),
            (2, 4, "a"),
            (6, 7, "a"),
            (4, 2, "b"),
        ];

        let span_events_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true).with_plain_encoding(),
                Field::new(consts::PARENT_ID, DataType::UInt16, true).with_plain_encoding(),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter_values(
                    span_event_data.iter().map(|d| d.0),
                )),
                Arc::new(UInt16Array::from_iter_values(
                    span_event_data.iter().map(|d| d.1),
                )),
                Arc::new(StringArray::from_iter_values(
                    span_event_data.iter().map(|d| d.2),
                )),
            ],
        )
        .unwrap();

        let span_events_attrs_rb = attrs_from_data::<UInt32Type>(
            vec![
                (1, "a"),
                (3, "a"),
                (4, "a"),
                (2, "b"),
                (3, "b"),
                (2, "a"),
                (0, "a"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        // for span links, we'll use basically the same ordering of IDs and attributes values
        // as span events, which will make asserting on it a bit easier. The only difference is,
        // we replace the span name with a trace_id that will sort in the same order.
        let span_links_data = [
            (0, 1, 2),
            (2, 2, 4),
            (1, 3, 3),
            (3, 5, 1),
            (2, 4, 1),
            (6, 7, 1),
            (4, 2, 2),
        ];
        let span_links_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true).with_plain_encoding(),
                Field::new(consts::PARENT_ID, DataType::UInt16, true).with_plain_encoding(),
                Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), false),
                Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter_values(
                    span_links_data.iter().map(|d| d.0),
                )),
                Arc::new(UInt16Array::from_iter_values(
                    span_links_data.iter().map(|d| d.1),
                )),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        span_links_data.iter().map(|d| u128::to_be_bytes(d.2)),
                    )
                    .unwrap(),
                ),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 8]; span_links_data.len()].into_iter(),
                    )
                    .unwrap(),
                ),
            ],
        )
        .unwrap();
        let span_links_attrs_rb = span_events_attrs_rb.clone();

        let mut batch = OtapArrowRecords::Traces(Traces::default());
        batch.set(ArrowPayloadType::Spans, spans_rb).unwrap();
        batch
            .set(ArrowPayloadType::SpanAttrs, span_attrs_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::ScopeAttrs, scope_attrs_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::ResourceAttrs, resource_attrs_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::SpanEvents, span_events_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::SpanEventAttrs, span_events_attrs_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::SpanLinks, span_links_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::SpanLinkAttrs, span_links_attrs_rb)
            .unwrap();

        batch.encode_transport_optimized().unwrap();

        let expected_struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, false)
                .with_encoding(consts::metadata::encodings::DELTA),
        ]);
        let expected_spans_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true)
                .with_encoding(consts::metadata::encodings::DELTA),
            Field::new(
                consts::RESOURCE,
                DataType::Struct(expected_struct_fields.clone()),
                true,
            ),
            Field::new(
                consts::SCOPE,
                DataType::Struct(expected_struct_fields.clone()),
                true,
            ),
            Field::new(consts::NAME, DataType::Utf8, true),
            Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), true),
            Field::new(
                consts::START_TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
            Field::new(
                consts::DURATION_TIME_UNIX_NANO,
                DataType::Duration(TimeUnit::Nanosecond),
                false,
            ),
            Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
        ]));

        let expected_spans_data = vec![
            (0, 0, "a", 0, 0),
            (0, 0, "a", 1, 1),
            (0, 0, "b", 0, 1),
            (0, 0, "b", 1, 1),
            (0, 1, "a", 0, 1),
            (0, 0, "a", 1, 1),
            (0, 0, "b", 0, 1),
            (0, 0, "b", 1, 1),
            (1, 1, "a", 0, 1),
            (0, 1, "a", 0, 1),
        ];

        let resource_ids = UInt16Array::from_iter_values(expected_spans_data.iter().map(|d| d.0));
        let scope_ids = UInt16Array::from_iter_values(expected_spans_data.iter().map(|d| d.1));
        let span_names = StringArray::from_iter_values(expected_spans_data.iter().map(|d| d.2));
        let trace_ids = FixedSizeBinaryArray::try_from_iter(
            expected_spans_data.iter().map(|d| u128::to_be_bytes(d.3)),
        )
        .unwrap();
        let span_ids = UInt16Array::from_iter_values(expected_spans_data.iter().map(|d| d.4));

        let expected_spans_rb = RecordBatch::try_new(
            expected_spans_schema.clone(),
            vec![
                Arc::new(span_ids),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(resource_ids)],
                    None,
                )),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(scope_ids)],
                    None,
                )),
                Arc::new(span_names),
                Arc::new(trace_ids),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0i64; 10])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(DurationNanosecondArray::from_iter_values(vec![0i64; 10])),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(vec![[0u8; 8]; 10].into_iter()).unwrap(),
                ),
            ],
        )
        .unwrap();

        let result_spans_rb = batch.get(ArrowPayloadType::Spans).unwrap();
        assert_eq!(result_spans_rb, &expected_spans_rb);

        // attr record batches will get sorted by key, then have the parent IDs remapped
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 1 -> 2, "a" -> 2
        // 2 -> 7, "a" -> 5
        // 4 -> 6, "b" -> 6
        // 2 -> 7, "b" -> 1
        // 5 -> 1, "c" -> 1
        // 1 -> 2, "c" -> 1
        // 7 -> 5, "c" -> 3
        // 2 -> 7, "c" -> 2
        let expected_span_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (2, "a"),
                (5, "a"),
                (6, "b"),
                (1, "b"),
                (1, "c"),
                (1, "c"),
                (3, "c"),
                (2, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_span_attrs_rb = batch.get(ArrowPayloadType::SpanAttrs).unwrap();
        assert_eq!(result_span_attrs_rb, &expected_span_attrs_rb);

        // expected scope attrs
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 0 -> 0, "a" -> 0
        // 2 -> 1, "a" -> 1
        // 1 -> 2, "a" -> 1
        // 3 -> 3, "a" -> 1
        // 1 -> 2, "b" -> 2
        // 1 -> 2, "b" -> 0
        // 3 -> 3, "b" -> 1
        // 2 -> 1, "c" -> 1
        let expected_scope_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (1, "a"),
                (1, "a"),
                (2, "b"),
                (0, "b"),
                (1, "b"),
                (1, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_scope_attrs_rb = batch.get(ArrowPayloadType::ScopeAttrs).unwrap();
        assert_eq!(result_scope_attrs_rb, &expected_scope_attrs_rb);

        // expected resource attrs
        //
        // note that because the record batch gets sorted by resource ID as the primary sort column
        // that there are no remapped IDs, so this is just the original resource attribute batch
        // sorted
        //
        // parent_id, val -> quasi-delta parent ID
        // 0, a -> 0
        // 1, a -> 1
        // 0, b -> 0
        // 1, b -> 1
        // 0, c -> 0
        // 1, c -> 1
        // 1, c -> 0
        //
        let expected_resource_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (0, "b"),
                (1, "b"),
                (0, "c"),
                (1, "c"),
                (0, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_resource_attrs_rb = batch.get(ArrowPayloadType::ResourceAttrs).unwrap();
        assert_eq!(result_resource_attrs_rb, &expected_resource_attrs_rb);

        // span events get sorted by name,parent_id and have the parent ID remapped. after sorting
        //  and ID remapping, we expect the record batch to look like this:
        //
        //  id:     parent_id:   name:   quasi-delta parent_id
        // (3 -> 0,  5 -> 1,     "a"     1
        // (6 -> 1,  7 -> 5,     "a"     4
        // (2 -> 2,  4 -> 6,     "a"     1
        // (0 -> 3,  1 -> 2,     "b"     2
        // (4 -> 4,  2 -> 7,     "b"     5
        // (1 -> 5,  3 -> 3,     "c"     3
        // (2 -> 6,  2 -> 7,     "d"     7
        //
        // then the IDs will get replaced
        //
        let expected_span_events_data = [
            (0, 1, "a"),
            (1, 4, "a"),
            (1, 1, "a"),
            (1, 2, "b"),
            (1, 5, "b"),
            (1, 3, "c"),
            (1, 7, "d"),
        ];
        let expected_span_events_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true)
                    .with_encoding(consts::metadata::encodings::DELTA),
                Field::new(consts::PARENT_ID, DataType::UInt16, true)
                    .with_encoding(consts::metadata::encodings::QUASI_DELTA),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter_values(
                    expected_span_events_data.iter().map(|d| d.0),
                )),
                Arc::new(UInt16Array::from_iter_values(
                    expected_span_events_data.iter().map(|d| d.1),
                )),
                Arc::new(StringArray::from_iter_values(
                    expected_span_events_data.iter().map(|d| d.2),
                )),
            ],
        )
        .unwrap();

        let result_span_events_rb = batch.get(ArrowPayloadType::SpanEvents).unwrap();
        assert_eq!(result_span_events_rb, &expected_span_events_rb);

        // because span links for this test case was constructed in a way that should sort and
        // remap the IDs in basically the same ways as span events, see the comment above that
        // expected record batch for comments about why this is data is expected
        let expected_span_links_data = [
            (0, 1, 1),
            (1, 4, 1),
            (1, 1, 1),
            (1, 2, 2),
            (1, 5, 2),
            (1, 3, 3),
            (1, 7, 4),
        ];
        let expected_span_links_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt32, true)
                    .with_encoding(consts::metadata::encodings::DELTA),
                Field::new(consts::PARENT_ID, DataType::UInt16, true)
                    .with_encoding(consts::metadata::encodings::QUASI_DELTA),
                Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), false),
                Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), false),
            ])),
            vec![
                Arc::new(UInt32Array::from_iter_values(
                    expected_span_links_data.iter().map(|d| d.0),
                )),
                Arc::new(UInt16Array::from_iter_values(
                    expected_span_links_data.iter().map(|d| d.1),
                )),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        expected_span_links_data
                            .iter()
                            .map(|d| u128::to_be_bytes(d.2)),
                    )
                    .unwrap(),
                ),
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![[0u8; 8]; expected_span_links_data.len()].into_iter(),
                    )
                    .unwrap(),
                ),
            ],
        )
        .unwrap();

        let result_span_links_rb = batch.get(ArrowPayloadType::SpanLinks).unwrap();
        assert_eq!(result_span_links_rb, &expected_span_links_rb);

        // expected span attributes
        //
        // parent_id -> remapped parent_id, val -> quasi-delta parent ID
        // 3 -> 0, "a"  -> 0
        // 0 -> 3, "a"  -> 3
        // 4 -> 4, "a"  -> 1
        // 1 -> 5, "a"  -> 1
        // 2 -> 6, "a"  -> 1
        // 3 -> 0, "b"  -> 0
        // 2 -> 6, "b"  -> 6
        let expected_span_events_attrs_rb = attrs_from_data::<UInt32Type>(
            vec![
                (0, "a"),
                (3, "a"),
                (1, "a"),
                (1, "a"),
                (1, "a"),
                (0, "b"),
                (6, "b"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_span_events_attrs_rb = batch.get(ArrowPayloadType::SpanEventAttrs).unwrap();
        assert_eq!(result_span_events_attrs_rb, &expected_span_events_attrs_rb);

        // we've constructed span links and span link attributes in a very similar way to span
        // events and span event attrs, so this check should also pass:
        let expected_span_link_attrs_rb = expected_span_events_attrs_rb.clone();
        let result_span_links_attrs_rb = batch.get(ArrowPayloadType::SpanLinkAttrs).unwrap();
        assert_eq!(result_span_links_attrs_rb, &expected_span_link_attrs_rb);
    }

    #[test]
    fn test_metric_encode_transport_optimized_ids() {
        let struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        ]);

        let metrics_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
            Field::new(
                consts::RESOURCE,
                DataType::Struct(struct_fields.clone()),
                true,
            ),
            Field::new(consts::SCOPE, DataType::Struct(struct_fields.clone()), true),
            Field::new(consts::METRIC_TYPE, DataType::UInt8, false),
            Field::new(consts::NAME, DataType::Utf8, true),
        ]));

        let metrics_data = vec![
            (0, 0, 0, "a", 9),
            (0, 0, 0, "b", 5),
            (0, 0, 1, "a", 1),
            (0, 0, 1, "b", 3),
            (0, 2, 0, "a", 0),
            (0, 2, 0, "b", 7),
            (0, 2, 1, "a", 4),
            (0, 2, 1, "b", 2),
            (1, 1, 0, "a", 6),
            (1, 3, 0, "a", 8),
        ];

        let resource_ids = UInt16Array::from_iter_values(metrics_data.iter().map(|d| d.0));
        let scope_ids = UInt16Array::from_iter_values(metrics_data.iter().map(|d| d.1));
        let metric_types = UInt8Array::from_iter_values(metrics_data.iter().map(|d| d.2));
        let metric_names = StringArray::from_iter_values(metrics_data.iter().map(|d| d.3));
        let ids = UInt16Array::from_iter_values(metrics_data.iter().map(|d| d.4));

        let metrics_rb = RecordBatch::try_new(
            metrics_schema.clone(),
            vec![
                Arc::new(ids),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(resource_ids)],
                    None,
                )),
                Arc::new(StructArray::new(
                    struct_fields.clone(),
                    vec![Arc::new(scope_ids)],
                    None,
                )),
                Arc::new(metric_types),
                Arc::new(metric_names),
            ],
        )
        .unwrap();

        let metric_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (2, "a"),
                (1, "c"),
                (2, "c"),
                (5, "c"),
                (7, "c"),
                (2, "b"),
                (4, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let scope_attrs = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (1, "b"),
                (2, "a"),
                (2, "c"),
                (0, "a"),
                (3, "a"),
                (3, "b"),
                (1, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let resource_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (1, "a"),
                (0, "a"),
                (1, "c"),
                (0, "c"),
                (1, "b"),
                (1, "c"),
                (0, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        // generate one record batch that we can use to test all the data points types
        let data_points_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt32, false).with_plain_encoding(),
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(
                consts::TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
        ]));
        let data_points_data = [(0, 9), (1, 5), (3, 7), (2, 2), (4, 1)];
        let ids = UInt32Array::from_iter_values(data_points_data.iter().map(|d| d.0));
        let parent_ids = UInt16Array::from_iter_values(data_points_data.iter().map(|d| d.1));
        let data_points_rb = RecordBatch::try_new(
            data_points_schema,
            vec![
                Arc::new(ids),
                Arc::new(parent_ids),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0i64; 5])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        // generate one record batch that can be used to test the data point attributes
        // for all metric types
        let data_point_attrs_rb = attrs_from_data::<UInt32Type>(
            vec![
                (1, "a"),
                (1, "b"),
                (3, "a"),
                (0, "d"),
                (2, "c"),
                (2, "a"),
                (3, "b"),
                (0, "b"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        // generate one record batch that can be used to test the exemplars for all
        // the metric types
        let exemplars_data = vec![
            // id, int value, double value, parent_id
            (9, None, None, 2),
            (1, Some(1), None, 1),
            (3, None, Some(2.0), 3),
            (2, Some(3), None, 3),
            (4, Some(4), None, 4),
            (5, None, Some(1.0), 1),
            (7, None, Some(3.0), 2),
            (6, Some(2), None, 4),
            (0, None, Some(3.0), 4),
            (8, None, None, 1),
        ];

        let exemplar_ids = UInt32Array::from_iter_values(exemplars_data.iter().map(|d| d.0));
        let exemplar_ints = Int64Array::from_iter(exemplars_data.iter().map(|d| d.1));
        let exemplar_doubles = Float64Array::from_iter(exemplars_data.iter().map(|d| d.2));
        let exemplar_parent_ids = UInt32Array::from_iter_values(exemplars_data.iter().map(|d| d.3));
        let exemplars_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt32, false).with_plain_encoding(),
            Field::new(consts::INT_VALUE, DataType::Int64, true),
            Field::new(consts::DOUBLE_VALUE, DataType::Float64, true),
            Field::new(consts::PARENT_ID, DataType::UInt32, false).with_plain_encoding(),
            Field::new(
                consts::TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
        ]));

        let exemplar_rb = RecordBatch::try_new(
            exemplars_schema,
            vec![
                Arc::new(exemplar_ids),
                Arc::new(exemplar_ints),
                Arc::new(exemplar_doubles),
                Arc::new(exemplar_parent_ids),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0i64; 10])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        let exemplar_attrs_rb = attrs_from_data::<UInt32Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (0, "b"),
                (3, "a"),
                (2, "b"),
                (4, "a"),
                (9, "b"),
                (1, "c"),
                (8, "d"),
            ],
            consts::metadata::encodings::PLAIN,
        );

        let mut batch = OtapArrowRecords::Metrics(Metrics::default());
        batch
            .set(ArrowPayloadType::UnivariateMetrics, metrics_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::MetricAttrs, metric_attrs_rb)
            .unwrap();
        batch
            .set(ArrowPayloadType::ScopeAttrs, scope_attrs)
            .unwrap();
        batch
            .set(ArrowPayloadType::ResourceAttrs, resource_attrs_rb)
            .unwrap();
        for payload_type in [
            ArrowPayloadType::SummaryDataPoints,
            ArrowPayloadType::NumberDataPoints,
            ArrowPayloadType::HistogramDataPoints,
            ArrowPayloadType::ExpHistogramDataPoints,
        ] {
            batch.set(payload_type, data_points_rb.clone()).unwrap();
        }
        for payload_type in [
            ArrowPayloadType::SummaryDpAttrs,
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::HistogramDpAttrs,
            ArrowPayloadType::ExpHistogramDpAttrs,
        ] {
            batch
                .set(payload_type, data_point_attrs_rb.clone())
                .unwrap();
        }

        for payload_type in [
            ArrowPayloadType::NumberDpExemplars,
            ArrowPayloadType::HistogramDpExemplars,
            ArrowPayloadType::ExpHistogramDpExemplars,
        ] {
            batch.set(payload_type, exemplar_rb.clone()).unwrap();
        }

        for payload_type in [
            ArrowPayloadType::NumberDpExemplarAttrs,
            ArrowPayloadType::HistogramDpExemplarAttrs,
            ArrowPayloadType::ExpHistogramDpExemplarAttrs,
        ] {
            batch.set(payload_type, exemplar_attrs_rb.clone()).unwrap();
        }

        batch.encode_transport_optimized().unwrap();

        let expected_metrics_data = vec![
            (0, 0, 0, "a", 0),
            (0, 0, 0, "b", 1),
            (0, 0, 1, "a", 1),
            (0, 0, 1, "b", 1),
            (0, 1, 0, "a", 1),
            (0, 0, 0, "b", 1),
            (0, 0, 1, "a", 1),
            (0, 0, 1, "b", 1),
            (1, 1, 0, "a", 1),
            (0, 1, 0, "a", 1),
        ];

        let resource_ids = UInt16Array::from_iter_values(expected_metrics_data.iter().map(|d| d.0));
        let scope_ids = UInt16Array::from_iter_values(expected_metrics_data.iter().map(|d| d.1));
        let metric_types = UInt8Array::from_iter_values(expected_metrics_data.iter().map(|d| d.2));
        let metric_names = StringArray::from_iter_values(expected_metrics_data.iter().map(|d| d.3));
        let ids = UInt16Array::from_iter_values(expected_metrics_data.iter().map(|d| d.4));

        let expected_struct_fields = Fields::from(vec![
            Field::new(consts::ID, DataType::UInt16, false)
                .with_encoding(consts::metadata::encodings::DELTA),
        ]);

        let expected_metrics_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true)
                .with_encoding(consts::metadata::encodings::DELTA),
            Field::new(
                consts::RESOURCE,
                DataType::Struct(expected_struct_fields.clone()),
                true,
            ),
            Field::new(
                consts::SCOPE,
                DataType::Struct(expected_struct_fields.clone()),
                true,
            ),
            Field::new(consts::METRIC_TYPE, DataType::UInt8, false),
            Field::new(consts::NAME, DataType::Utf8, true),
        ]));

        let expected_metrics_rb = RecordBatch::try_new(
            expected_metrics_schema.clone(),
            vec![
                Arc::new(ids),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(resource_ids)],
                    None,
                )),
                Arc::new(StructArray::new(
                    expected_struct_fields.clone(),
                    vec![Arc::new(scope_ids)],
                    None,
                )),
                Arc::new(metric_types),
                Arc::new(metric_names),
            ],
        )
        .unwrap();

        let result_metrics_rb = batch.get(ArrowPayloadType::UnivariateMetrics).unwrap();
        assert_eq!(result_metrics_rb, &expected_metrics_rb);

        // attr record batches will get sorted by type,key,val then have the parent IDs remapped
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 1 -> 2, "a" -> 2
        // 2 -> 7, "a" -> 5
        // 4 -> 6, "b" -> 6
        // 2 -> 7, "b" -> 1
        // 5 -> 1, "c" -> 1
        // 1 -> 2, "c" -> 1
        // 7 -> 5, "c" -> 3
        // 2 -> 7, "c" -> 2
        let expected_metrics_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (2, "a"),
                (5, "a"),
                (6, "b"),
                (1, "b"),
                (1, "c"),
                (1, "c"),
                (3, "c"),
                (2, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_metrics_attrs_rb = batch.get(ArrowPayloadType::MetricAttrs).unwrap();
        assert_eq!(result_metrics_attrs_rb, &expected_metrics_attrs_rb);

        // expected scope attrs
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 0 -> 0, "a" -> 0
        // 2 -> 1, "a" -> 1
        // 1 -> 2, "a" -> 1
        // 3 -> 3, "a" -> 1
        // 1 -> 2, "b" -> 2
        // 1 -> 2, "b" -> 0
        // 3 -> 3, "b" -> 1
        // 2 -> 1, "c" -> 1
        let expected_scope_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (1, "a"),
                (1, "a"),
                (2, "b"),
                (0, "b"),
                (1, "b"),
                (1, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_scope_attrs_rb = batch.get(ArrowPayloadType::ScopeAttrs).unwrap();
        assert_eq!(result_scope_attrs_rb, &expected_scope_attrs_rb);

        // expected resource attrs
        //
        // note that because the record batch gets sorted by resource ID as the primary sort column
        // that there are no remapped IDs, so this is just the original resource attribute batch
        // sorted
        //
        // parent_id, val -> quasi-delta parent ID
        // 0, a -> 0
        // 1, a -> 1
        // 0, b -> 0
        // 1, b -> 1
        // 0, c -> 0
        // 1, c -> 1
        // 1, c -> 0
        //
        let expected_resource_attrs_rb = attrs_from_data::<UInt16Type>(
            vec![
                (0, "a"),
                (1, "a"),
                (0, "b"),
                (1, "b"),
                (0, "c"),
                (1, "c"),
                (0, "c"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        let result_resource_attrs_rb = batch.get(ArrowPayloadType::ResourceAttrs).unwrap();
        assert_eq!(result_resource_attrs_rb, &expected_resource_attrs_rb);

        // expected metrics data points data
        //
        // after sorting the data points by parent ID, and remapping the ID column, we end up
        // with plain-encoded IDs like follows:
        //
        // id:     parent_id
        // 0 -> 0,  9 -> 0
        // 1 -> 1,  5 -> 1
        // 4 -> 2,  1 -> 2
        // 3 -> 3,  7 -> 5
        // 2 -> 4,  2 -> 7

        let expected_data_points_data = [(0, 0), (1, 1), (1, 1), (1, 3), (1, 2)];

        let ids = UInt32Array::from_iter_values(expected_data_points_data.iter().map(|d| d.0));
        let parent_ids =
            UInt16Array::from_iter_values(expected_data_points_data.iter().map(|d| d.1));

        let expected_data_points_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt32, false)
                .with_encoding(consts::metadata::encodings::DELTA),
            Field::new(consts::PARENT_ID, DataType::UInt16, false)
                .with_encoding(consts::metadata::encodings::DELTA),
            Field::new(
                consts::TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
        ]));
        let expected_data_points_rb = RecordBatch::try_new(
            expected_data_points_schema,
            vec![
                Arc::new(ids),
                Arc::new(parent_ids),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0i64; 5])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        for payload_type in [
            ArrowPayloadType::SummaryDataPoints,
            ArrowPayloadType::NumberDataPoints,
            ArrowPayloadType::HistogramDataPoints,
            ArrowPayloadType::ExpHistogramDataPoints,
        ] {
            let result_data_points = batch.get(payload_type).unwrap();
            assert_eq!(result_data_points, &expected_data_points_rb);
        }

        // expected data points attributes
        //
        // after remapping the IDs, and sorting by types/keys/values we end up with data like this:
        //
        // parent_id -> remapped parent id, value -> quasi-delta encoded parent ID
        // 1 -> 1, "a" ->  1
        // 3 -> 3, "a" ->  2
        // 2 -> 4, "a" ->  1
        // 0 -> 0, "b" ->  0
        // 1 -> 1, "b" ->  1
        // 3 -> 3, "b" ->  2
        // 2 -> 4, "c" ->  4
        // 0 -> 0, "d" ->  0
        let expected_dp_attrs_rb = attrs_from_data::<UInt32Type>(
            vec![
                (1, "a"),
                (2, "a"),
                (1, "a"),
                (0, "b"),
                (1, "b"),
                (2, "b"),
                (4, "c"),
                (0, "d"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );

        for payload_type in [
            ArrowPayloadType::SummaryDpAttrs,
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::HistogramDpAttrs,
            ArrowPayloadType::ExpHistogramDpAttrs,
        ] {
            let result_dp_attrs_rb = batch.get(payload_type).unwrap();
            assert_eq!(result_dp_attrs_rb, &expected_dp_attrs_rb);
        }

        // expected exemplar data:
        //
        // After remapping the parent IDs, sorting by type, value, parent ID, then encoding the
        // ID column, we end up with data like:
        //
        //  id      int val,  double val, parent_id, quasi-delta parent id
        // 1 -> 0,  1,        None,       1 -> 1     1
        // 6 -> 1,  2,        None,       4 -> 2     2
        // 2 -> 2,  3,        None,       3 -> 3     3
        // 4 -> 3,  4,        None,       4 -> 2     2
        // 5 -> 4,  None,     1.0,        1 -> 1     1
        // 3 -> 5,  None,     2.0,        3 -> 3     3
        // 0 -> 6,  None,     3.0,        4 -> 2     2
        // 7 -> 7,  None,     3.0,        2 -> 4     2
        // 8 -> 8   None,     None,       1 -> 1     1
        // 9 -> 9   None,     None,       2 -> 4     3

        let expected_exemplar_data = vec![
            (0, Some(1), None, 1),
            (1, Some(2), None, 2),
            (1, Some(3), None, 3),
            (1, Some(4), None, 2),
            (1, None, Some(1.0), 1),
            (1, None, Some(2.0), 3),
            (1, None, Some(3.0), 2),
            (1, None, Some(3.0), 2),
            (1, None, None, 1),
            (1, None, None, 3),
        ];
        let exemplar_ids =
            UInt32Array::from_iter_values(expected_exemplar_data.iter().map(|d| d.0));
        let exemplar_int_vals = Int64Array::from_iter(expected_exemplar_data.iter().map(|d| d.1));
        let exemplar_double_vals =
            Float64Array::from_iter(expected_exemplar_data.iter().map(|d| d.2));
        let exemplar_parent_ids =
            UInt32Array::from_iter_values(expected_exemplar_data.iter().map(|d| d.3));

        let expected_exemplar_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt32, false)
                .with_encoding(consts::metadata::encodings::DELTA),
            Field::new(consts::INT_VALUE, DataType::Int64, true),
            Field::new(consts::DOUBLE_VALUE, DataType::Float64, true),
            Field::new(consts::PARENT_ID, DataType::UInt32, false)
                .with_encoding(consts::metadata::encodings::QUASI_DELTA),
            Field::new(
                consts::TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
        ]));

        let expected_exemplar_rb = RecordBatch::try_new(
            expected_exemplar_schema,
            vec![
                Arc::new(exemplar_ids),
                Arc::new(exemplar_int_vals),
                Arc::new(exemplar_double_vals),
                Arc::new(exemplar_parent_ids),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0i64; 10])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        for payload_type in [
            ArrowPayloadType::NumberDpExemplars,
            ArrowPayloadType::HistogramDpExemplars,
            ArrowPayloadType::ExpHistogramDpExemplars,
        ] {
            let result_exemplar_rb = batch.get(payload_type).unwrap();
            assert_eq!(result_exemplar_rb, &expected_exemplar_rb);
        }

        // expected exemplar attributes:
        //
        // original parent_id --> remapped parent_id, val --> quasi-delta parent ID
        // 1 -> 0, "a" -> 0
        // 4 -> 3, "a" -> 3
        // 3 -> 5, "a" -> 2
        // 0 -> 6, "a" -> 1
        // 2 -> 2, "b" -> 2
        // 0 -> 6, "b" -> 4
        // 9 -> 9, "b" -> 3
        // 1 -> 0, "c" -> 0
        // 8 -> 8, "d" -> 8

        let expected_exemplar_attrs_rb = attrs_from_data::<UInt32Type>(
            vec![
                (0, "a"),
                (3, "a"),
                (2, "a"),
                (1, "a"),
                (2, "b"),
                (4, "b"),
                (3, "b"),
                (0, "c"),
                (8, "d"),
            ],
            consts::metadata::encodings::QUASI_DELTA,
        );
        for payload_type in [
            ArrowPayloadType::NumberDpExemplarAttrs,
            ArrowPayloadType::HistogramDpExemplarAttrs,
            ArrowPayloadType::ExpHistogramDpExemplarAttrs,
        ] {
            let result_exemplar_attrs_rb = batch.get(payload_type).unwrap();
            assert_eq!(result_exemplar_attrs_rb, &expected_exemplar_attrs_rb);
        }
    }

    // Tests to catch trait implementation issues
    #[test]
    fn test_logs_trait_implementation() {
        let logs = Logs::new();

        assert_eq!(Logs::COUNT, 4); // Logs should have 4 batches

        // Test into_batches()
        let batches = logs.clone().into_batches();
        assert_eq!(batches.len(), Logs::COUNT);

        // Test into_raw().batches()
        assert_eq!(logs.into_raw().batches().len(), Logs::COUNT);
    }

    #[test]
    fn test_metrics_trait_implementation() {
        let metrics = Metrics::new();

        assert_eq!(Metrics::COUNT, 19); // Metrics should have 19 batches

        // Test into_batches()
        let batches = metrics.clone().into_batches();
        assert_eq!(batches.len(), Metrics::COUNT);

        // Test into_raw().batches()
        assert_eq!(metrics.into_raw().batches().len(), Metrics::COUNT);
    }

    #[test]
    fn test_traces_trait_implementation() {
        let traces = Traces::new();

        assert_eq!(Traces::COUNT, 8); // Traces should have 8 batches

        // Test into_batches()
        let batches = traces.clone().into_batches();
        assert_eq!(batches.len(), Traces::COUNT);

        // Test into_raw().batches()
        assert_eq!(traces.into_raw().batches().len(), Traces::COUNT);
    }

    #[test]
    fn test_idx_to_payload_type() {
        test_idx_to_payload_type_impl::<Logs>();
        test_idx_to_payload_type_impl::<Metrics>();
        test_idx_to_payload_type_impl::<Traces>();
    }

    fn test_idx_to_payload_type_impl<T: OtapBatchStore>() {
        for i in 0..T::allowed_payload_types().len() {
            assert_eq!(T::payload_type_at_idx(i), T::allowed_payload_types()[i]);
        }
    }
}
