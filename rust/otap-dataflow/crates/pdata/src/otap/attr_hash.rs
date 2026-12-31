// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Order-independent 128-bit multiset attribute hashing over OTAP attribute
//! record batches (`AttrHasher`) and OpenTelemetry metric stream identity
//! hashing (`MetricIdentityHasher`, `mix_metric_identity`, `mix_series_hash`).
//!
//! `MetricIdentityHasher` covers the same logical stream-identity fields as
//! `temporal_reaggregation_processor::identity` (resource attributes, scope
//! name, version, and attributes, metric name, unit, metric type, normalized
//! monotonicity, and normalized aggregation temporality), paired with datapoint
//! attributes via `mix_series_hash`. Migrating
//! `temporal_reaggregation_processor` to reuse this module is deferred to a
//! follow-up PR; until then, two behavioral differences remain:
//!
//! - Digest representation: this module mixes per-entry hashes via wrapping
//!   64-bit addition into `[u64; 2]` (an order-independent multiset) and hashes
//!   all metric fields into a 128-bit digest, whereas
//!   `temporal_reaggregation_processor::identity` sorts attributes by key into
//!   a single `xxh3_128` call and retains raw string slices on `ScopeId` and
//!   `MetricId`. Digests therefore differ between the two modules.
//! - Complex attributes: this module hashes CBOR `Map` (unordered) and `Slice`
//!   (ordered) values, whereas `temporal_reaggregation_processor::identity`
//!   currently skips `Array` and `KeyValueList` attributes.

use crate::OtapArrowRecords;
use crate::arrays::{
    ByteArrayAccessor, MaybeDictArrayAccessor, NullableArrayAccessor, get_required_array,
};
use crate::cbor::{
    CBOR_BREAK, CBOR_MAJOR_ARRAY, CBOR_MAJOR_BYTES, CBOR_MAJOR_MAP, CBOR_MAJOR_NINT,
    CBOR_MAJOR_SIMPLE, CBOR_MAJOR_TAG, CBOR_MAJOR_TEXT, CBOR_MAJOR_UINT, CborArg, CborCursor,
    decode_f16,
};
use crate::error::Error as PdataError;
use crate::otlp::attributes::AttributeValueType;
use crate::otlp::metrics::MetricType;
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts;
use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, BooleanArray, DictionaryArray, Float64Array, Int32Array,
    Int64Array, PrimitiveArray, RecordBatch, StringArray, StructArray, UInt8Array, UInt16Array,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, UInt8Type, UInt16Type};
use arrow::error::ArrowError;
use hashbrown::HashMap;
use xxhash_rust::xxh3::{Xxh3, xxh3_128};

/// Upper bound for direct flat-vector indexing of `parent_id` values before falling
/// back to the sparse hash map.
const DENSE_ID_LIMIT: usize = 65_536;

const K0: u64 = 0x9E37_79B9_7F4A_7C15;
const K1: u64 = 0xBF58_476D_1CE4_E5B9;
const K2: u64 = 0x94D0_49BB_1331_11EB;
const K3: u64 = 0xD6E8_FEB8_6659_FD93;

/// 128-bit multiset attribute hash stored as `[u64; 2]` (8-byte alignment) rather than `u128`
/// (16-byte alignment) so `hashbrown::HashMap` bucket tuples `(AttrHash, SeriesEntry<S>)` do not
/// waste 8 bytes of tail padding when `size_of::<SeriesEntry<S>>()` is an odd multiple of 8.
pub type AttrHash = [u64; 2];

#[derive(Debug, Default)]
struct IdHashAccum {
    dense: Vec<AttrHash>,
    max_dense_id: Option<usize>,
    sparse: HashMap<u32, AttrHash>,
}

impl IdHashAccum {
    fn clear(&mut self) {
        if let Some(max_id) = self.max_dense_id.take() {
            let end = (max_id + 1).min(self.dense.len());
            self.dense[..end].fill([0, 0]);
        }
        self.sparse.clear();
    }

    #[inline]
    fn add(&mut self, parent_id: u32, lo: u64, hi: u64) {
        let idx = parent_id as usize;
        let slot = if idx < DENSE_ID_LIMIT {
            if idx >= self.dense.len() {
                let next_len = (idx + 1).next_power_of_two().min(DENSE_ID_LIMIT);
                self.dense.resize(next_len, [0, 0]);
            }
            self.max_dense_id = Some(self.max_dense_id.map_or(idx, |cur| cur.max(idx)));
            &mut self.dense[idx]
        } else {
            self.sparse.entry(parent_id).or_insert([0, 0])
        };
        slot[0] = slot[0].wrapping_add(lo);
        slot[1] = slot[1].wrapping_add(hi);
    }

    #[inline]
    fn get(&self, parent_id: u32) -> AttrHash {
        let idx = parent_id as usize;
        if idx < DENSE_ID_LIMIT {
            self.dense.get(idx).copied().unwrap_or([0, 0])
        } else {
            self.sparse.get(&parent_id).copied().unwrap_or([0, 0])
        }
    }
}

/// Order-independent 128-bit multiset attribute hasher for OTAP `Attributes` record batches.
///
/// Pre-hashes dictionary key/value arrays once per batch so per-row hashing reduces to array
/// lookups and 128-bit integer mixing, while producing identical hashes regardless of whether
/// columns are dictionary-encoded, plain, or omitted due to default values.
#[derive(Debug, Default)]
pub struct AttrHasher {
    accum: IdHashAccum,
    key_dict_hashes: Vec<u128>,
    str_dict_hashes: Vec<u128>,
    bytes_dict_hashes: Vec<u128>,
    ser_dict_hashes: Vec<u128>,
}

impl AttrHasher {
    /// Return the accumulated 128-bit attribute multiset hash for `parent_id`.
    #[inline]
    #[must_use]
    pub fn get(&self, parent_id: u32) -> AttrHash {
        self.accum.get(parent_id)
    }

    /// Populate multiset hashes from an optional OTAP attributes [`RecordBatch`].
    pub fn populate<P>(&mut self, attrs_rb: Option<&RecordBatch>) -> Result<(), PdataError>
    where
        P: ArrowPrimitiveType,
        P::Native: Into<u32>,
    {
        let Self {
            accum,
            key_dict_hashes,
            str_dict_hashes,
            bytes_dict_hashes,
            ser_dict_hashes,
        } = self;
        accum.clear();
        let Some(rb) = attrs_rb else {
            return Ok(());
        };
        let num_rows = rb.num_rows();
        if num_rows == 0 {
            return Ok(());
        }

        let parent_id_arr = get_required_array(rb, consts::PARENT_ID)?;
        let keys = StrColHash::try_new(
            get_required_array(rb, consts::ATTRIBUTE_KEY)?,
            key_dict_hashes,
        )?;
        let type_arr = get_required_array(rb, consts::ATTRIBUTE_TYPE)?;
        let types = type_arr
            .as_any()
            .downcast_ref::<UInt8Array>()
            .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
                name: consts::ATTRIBUTE_TYPE.into(),
                actual: type_arr.data_type().clone(),
                expect: DataType::UInt8,
            })?;
        let hasher = RowHasher {
            type_vals: types.values().as_ref(),
            type_nulls: types.nulls(),
            keys,
            strs: rb
                .column_by_name(consts::ATTRIBUTE_STR)
                .map(|c| StrColHash::try_new(c, str_dict_hashes))
                .transpose()?,
            ints: rb
                .column_by_name(consts::ATTRIBUTE_INT)
                .map(IntCol::try_new)
                .transpose()?,
            doubles: rb
                .column_by_name(consts::ATTRIBUTE_DOUBLE)
                .and_then(|c| c.as_any().downcast_ref::<Float64Array>()),
            bools: rb
                .column_by_name(consts::ATTRIBUTE_BOOL)
                .and_then(|c| c.as_any().downcast_ref::<BooleanArray>()),
            bytes: rb
                .column_by_name(consts::ATTRIBUTE_BYTES)
                .map(|c| BytesColHash::try_new(c, bytes_dict_hashes, xxh3_128))
                .transpose()?,
            sers: rb
                .column_by_name(consts::ATTRIBUTE_SER)
                .map(|c| BytesColHash::try_new(c, ser_dict_hashes, hash_cbor_bytes))
                .transpose()?,
            empty_str_hash: xxh3_128(b""),
        };

        if let Some(plain) = parent_id_arr.as_any().downcast_ref::<PrimitiveArray<P>>()
            && plain.nulls().is_none()
        {
            for (row, &pid) in plain.values().as_ref().iter().enumerate() {
                let (lo, hi) = hasher.hash_row(row);
                accum.add(pid.into(), lo, hi);
            }
            return Ok(());
        }

        let parent_ids = MaybeDictArrayAccessor::<PrimitiveArray<P>>::try_new(parent_id_arr)?;
        for row in 0..num_rows {
            if let Some(pid) = parent_ids.value_at(row) {
                let (lo, hi) = hasher.hash_row(row);
                accum.add(pid.into(), lo, hi);
            }
        }
        Ok(())
    }
}

struct RowHasher<'a> {
    type_vals: &'a [u8],
    type_nulls: Option<&'a NullBuffer>,
    keys: StrColHash<'a>,
    strs: Option<StrColHash<'a>>,
    ints: Option<IntCol<'a>>,
    doubles: Option<&'a Float64Array>,
    bools: Option<&'a BooleanArray>,
    bytes: Option<BytesColHash<'a>>,
    sers: Option<BytesColHash<'a>>,
    empty_str_hash: u128,
}

impl RowHasher<'_> {
    #[inline(always)]
    fn hash_row(&self, row: usize) -> (u64, u64) {
        const STR_TY: u8 = AttributeValueType::Str as u8;
        const INT_TY: u8 = AttributeValueType::Int as u8;
        const DBL_TY: u8 = AttributeValueType::Double as u8;
        const BOOL_TY: u8 = AttributeValueType::Bool as u8;
        const BYTES_TY: u8 = AttributeValueType::Bytes as u8;
        const MAP_TY: u8 = AttributeValueType::Map as u8;
        const SLICE_TY: u8 = AttributeValueType::Slice as u8;

        let val_type = if self.type_nulls.is_none_or(|n| n.is_valid(row)) {
            self.type_vals[row]
        } else {
            0
        };
        let kh = self.keys.hash_at(row, self.empty_str_hash);
        let vh: u128 = match val_type {
            STR_TY => self
                .strs
                .as_ref()
                .map_or(self.empty_str_hash, |c| c.hash_at(row, self.empty_str_hash)),
            INT_TY => mix_scalar(self.ints.as_ref().map_or(0, |c| c.val_at(row)) as u64),
            DBL_TY => mix_scalar(
                self.doubles
                    .and_then(|c| c.is_valid(row).then(|| c.value(row)))
                    .unwrap_or(0.0)
                    .to_bits(),
            ),
            BOOL_TY => mix_scalar(u64::from(
                self.bools
                    .and_then(|c| c.is_valid(row).then(|| c.value(row)))
                    .unwrap_or(false),
            )),
            BYTES_TY => self.bytes.as_ref().map_or(self.empty_str_hash, |c| {
                c.hash_at(row, self.empty_str_hash, xxh3_128)
            }),
            MAP_TY | SLICE_TY => self.sers.as_ref().map_or(self.empty_str_hash, |c| {
                c.hash_at(row, self.empty_str_hash, hash_cbor_bytes)
            }),
            _ => 0,
        };
        combine_kv(val_type, kh, vh)
    }
}

const MAX_CBOR_DEPTH: usize = 64;

const CBOR_TAG_UINT: u8 = 1;
const CBOR_TAG_NINT: u8 = 2;
const CBOR_TAG_BYTES: u8 = 3;
const CBOR_TAG_TEXT: u8 = 4;
const CBOR_TAG_ARRAY: u8 = 5;
const CBOR_TAG_MAP: u8 = 6;
const CBOR_TAG_SEMANTIC: u8 = 7;
const CBOR_TAG_SIMPLE: u8 = 8;
const CBOR_TAG_FLOAT: u8 = 9;
const CBOR_TAG_MAP_ENTRY: u8 = 10;
const CBOR_TAG_SEQ_ELEM: u8 = 11;

/// Hashes serialized CBOR attribute values (`Map` / `Slice`) without heap allocations,
/// treating maps recursively as unordered key-value multisets (including maps inside arrays)
/// while preserving array element order. Falls back to `xxh3_128(raw)` for empty, malformed,
/// or excessively nested inputs.
fn hash_cbor_bytes(raw: &[u8]) -> u128 {
    if raw.is_empty() {
        return xxh3_128(b"");
    }
    let mut cur = CborCursor::with_max_depth(raw, MAX_CBOR_DEPTH);
    match hash_cbor_item(&mut cur, 0) {
        Some(h) if cur.is_at_end() => h,
        _ => xxh3_128(raw),
    }
}

#[inline]
fn pair_to_u128(lo: u64, hi: u64) -> u128 {
    u128::from(lo) | (u128::from(hi) << 64)
}

#[inline]
fn mix_cbor_val(tag: u8, v: u128) -> u128 {
    let (lo, hi) = combine_kv(tag, mix_scalar(u64::from(tag)), v);
    pair_to_u128(lo, hi)
}

fn cbor_hash_bytes_or_text(cur: &mut CborCursor<'_>, major: u8, ai: u8) -> Option<u128> {
    match cur.read_arg(ai).ok()? {
        CborArg::Indefinite => {
            let mut hasher = Xxh3::new();
            loop {
                if cur.peek_byte() == Some(CBOR_BREAK) {
                    let _ = cur.read_byte().ok()?;
                    return Some(hasher.digest128());
                }
                let (chunk_major, chunk_ai) = cur.read_head().ok()?;
                if chunk_major != major {
                    return None;
                }
                let CborArg::Val(n) = cur.read_arg(chunk_ai).ok()? else {
                    return None;
                };
                let len = usize::try_from(n).ok()?;
                hasher.update(cur.take_bytes(len).ok()?);
            }
        }
        CborArg::Val(n) => {
            let len = usize::try_from(n).ok()?;
            Some(xxh3_128(cur.take_bytes(len).ok()?))
        }
    }
}

fn hash_cbor_item(cur: &mut CborCursor<'_>, depth: usize) -> Option<u128> {
    if depth >= cur.max_depth() {
        return None;
    }
    let (major, ai) = cur.read_head().ok()?;
    match major {
        CBOR_MAJOR_UINT => {
            let CborArg::Val(v) = cur.read_arg(ai).ok()? else {
                return None;
            };
            Some(mix_cbor_val(CBOR_TAG_UINT, mix_scalar(v)))
        }
        CBOR_MAJOR_NINT => {
            let CborArg::Val(v) = cur.read_arg(ai).ok()? else {
                return None;
            };
            Some(mix_cbor_val(CBOR_TAG_NINT, mix_scalar(v)))
        }
        CBOR_MAJOR_BYTES => Some(mix_cbor_val(
            CBOR_TAG_BYTES,
            cbor_hash_bytes_or_text(cur, CBOR_MAJOR_BYTES, ai)?,
        )),
        CBOR_MAJOR_TEXT => Some(mix_cbor_val(
            CBOR_TAG_TEXT,
            cbor_hash_bytes_or_text(cur, CBOR_MAJOR_TEXT, ai)?,
        )),
        CBOR_MAJOR_ARRAY => {
            let mut acc = mix_cbor_val(CBOR_TAG_ARRAY, 0);
            let mut count = 0u64;
            match cur.read_arg(ai).ok()? {
                CborArg::Indefinite => loop {
                    if cur.peek_byte() == Some(CBOR_BREAK) {
                        let _ = cur.read_byte().ok()?;
                        break;
                    }
                    let elem = hash_cbor_item(cur, depth + 1)?;
                    let (lo, hi) = combine_kv(CBOR_TAG_SEQ_ELEM, acc ^ mix_scalar(count), elem);
                    acc = pair_to_u128(lo, hi);
                    count = count.checked_add(1)?;
                },
                CborArg::Val(len) => {
                    if usize::try_from(len).ok()? > cur.remaining_len() {
                        return None;
                    }
                    for i in 0..len {
                        let elem = hash_cbor_item(cur, depth + 1)?;
                        let (lo, hi) = combine_kv(CBOR_TAG_SEQ_ELEM, acc ^ mix_scalar(i), elem);
                        acc = pair_to_u128(lo, hi);
                    }
                    count = len;
                }
            }
            Some(mix_cbor_val(CBOR_TAG_ARRAY, acc ^ mix_scalar(count)))
        }
        CBOR_MAJOR_MAP => {
            let (mut sum_lo, mut sum_hi) = (0u64, 0u64);
            let mut count = 0u64;
            match cur.read_arg(ai).ok()? {
                CborArg::Indefinite => loop {
                    if cur.peek_byte() == Some(CBOR_BREAK) {
                        let _ = cur.read_byte().ok()?;
                        break;
                    }
                    let kh = hash_cbor_item(cur, depth + 1)?;
                    let vh = hash_cbor_item(cur, depth + 1)?;
                    let (lo, hi) = combine_kv(CBOR_TAG_MAP_ENTRY, kh, vh);
                    sum_lo = sum_lo.wrapping_add(lo);
                    sum_hi = sum_hi.wrapping_add(hi);
                    count = count.checked_add(1)?;
                },
                CborArg::Val(len) => {
                    if usize::try_from(len).ok()?.saturating_mul(2) > cur.remaining_len() {
                        return None;
                    }
                    for _ in 0..len {
                        let kh = hash_cbor_item(cur, depth + 1)?;
                        let vh = hash_cbor_item(cur, depth + 1)?;
                        let (lo, hi) = combine_kv(CBOR_TAG_MAP_ENTRY, kh, vh);
                        sum_lo = sum_lo.wrapping_add(lo);
                        sum_hi = sum_hi.wrapping_add(hi);
                    }
                    count = len;
                }
            }
            let (lo, hi) = combine_kv(
                CBOR_TAG_MAP,
                mix_scalar(count),
                pair_to_u128(sum_lo, sum_hi),
            );
            Some(pair_to_u128(lo, hi))
        }
        CBOR_MAJOR_TAG => {
            let CborArg::Val(tag) = cur.read_arg(ai).ok()? else {
                return None;
            };
            let inner = hash_cbor_item(cur, depth + 1)?;
            let (lo, hi) = combine_kv(CBOR_TAG_SEMANTIC, mix_scalar(tag), inner);
            Some(pair_to_u128(lo, hi))
        }
        CBOR_MAJOR_SIMPLE => match ai {
            0..=23 => Some(mix_cbor_val(CBOR_TAG_SIMPLE, mix_scalar(u64::from(ai)))),
            24 => {
                let v = cur.read_byte().ok()?;
                if v < 32 {
                    return None;
                }
                Some(mix_cbor_val(CBOR_TAG_SIMPLE, mix_scalar(u64::from(v))))
            }
            25 => {
                let bits = u16::from_be_bytes(cur.take_bytes(2).ok()?.try_into().ok()?);
                Some(mix_cbor_val(
                    CBOR_TAG_FLOAT,
                    mix_scalar(decode_f16(bits).to_bits()),
                ))
            }
            26 => {
                let bits = u32::from_be_bytes(cur.take_bytes(4).ok()?.try_into().ok()?);
                let val = f64::from(f32::from_bits(bits));
                Some(mix_cbor_val(CBOR_TAG_FLOAT, mix_scalar(val.to_bits())))
            }
            27 => {
                let bits = u64::from_be_bytes(cur.take_bytes(8).ok()?.try_into().ok()?);
                Some(mix_cbor_val(CBOR_TAG_FLOAT, mix_scalar(bits)))
            }
            _ => None,
        },
        _ => None,
    }
}

#[inline(always)]
fn widen_mul(a: u64, b: u64) -> u128 {
    (a as u128).wrapping_mul(b as u128)
}

#[inline(always)]
fn mix_scalar(v: u64) -> u128 {
    let x = (v ^ K0).wrapping_mul(K1);
    widen_mul(x ^ (x >> 32), K2)
}

#[inline(always)]
fn combine_kv(val_type: u8, kh: u128, vh: u128) -> (u64, u64) {
    let type_mix = (val_type as u64).wrapping_add(1).wrapping_mul(K3);
    let a = (kh as u64) ^ ((vh >> 64) as u64).wrapping_add(type_mix);
    let b = ((kh >> 64) as u64) ^ (vh as u64).wrapping_add(type_mix ^ K0);
    let p1 = widen_mul(a ^ K1, b ^ K2);
    let p2 = widen_mul(a.wrapping_add(K3), b.wrapping_add(K1));
    let mut lo = (p1 as u64) ^ ((p2 >> 64) as u64);
    let hi = ((p1 >> 64) as u64) ^ (p2 as u64);
    if lo == 0 && hi == 0 {
        lo = 1;
    }
    (lo, hi)
}

enum DictKeys<'a> {
    U8(&'a [u8], Option<&'a NullBuffer>),
    U16(&'a [u16], Option<&'a NullBuffer>),
}

impl DictKeys<'_> {
    #[inline(always)]
    fn index_at(&self, row: usize) -> Option<usize> {
        match *self {
            Self::U8(keys, nulls) => nulls
                .is_none_or(|n| n.is_valid(row))
                .then(|| keys[row] as usize),
            Self::U16(keys, nulls) => nulls
                .is_none_or(|n| n.is_valid(row))
                .then(|| keys[row] as usize),
        }
    }
}

fn downcast_dict<'a, V: 'static>(col: &'a ArrayRef) -> Option<(DictKeys<'a>, &'a V)> {
    if let Some(d) = col.as_any().downcast_ref::<DictionaryArray<UInt8Type>>()
        && let Some(v) = d.values().as_any().downcast_ref::<V>()
    {
        return Some((
            DictKeys::U8(d.keys().values().as_ref(), d.keys().nulls()),
            v,
        ));
    }
    if let Some(d) = col.as_any().downcast_ref::<DictionaryArray<UInt16Type>>()
        && let Some(v) = d.values().as_any().downcast_ref::<V>()
    {
        return Some((
            DictKeys::U16(d.keys().values().as_ref(), d.keys().nulls()),
            v,
        ));
    }
    None
}

enum IntCol<'a> {
    Plain {
        vals: &'a [i64],
        nulls: Option<&'a NullBuffer>,
    },
    Dict {
        keys: DictKeys<'a>,
        vals: &'a [i64],
        val_nulls: Option<&'a NullBuffer>,
    },
}

impl<'a> IntCol<'a> {
    fn try_new(col: &'a ArrayRef) -> Result<Self, PdataError> {
        if let Some(arr) = col.as_any().downcast_ref::<Int64Array>() {
            return Ok(Self::Plain {
                vals: arr.values().as_ref(),
                nulls: arr.nulls(),
            });
        }
        if let Some((keys, v)) = downcast_dict::<Int64Array>(col) {
            return Ok(Self::Dict {
                keys,
                vals: v.values().as_ref(),
                val_nulls: v.nulls(),
            });
        }
        Err(PdataError::ColumnDataTypeMismatch {
            name: consts::ATTRIBUTE_INT.into(),
            expect: DataType::Int64,
            actual: col.data_type().clone(),
        })
    }

    #[inline(always)]
    fn val_at(&self, row: usize) -> i64 {
        match self {
            Self::Plain { vals, nulls } => {
                if nulls.is_none_or(|n| n.is_valid(row)) {
                    vals[row]
                } else {
                    0
                }
            }
            Self::Dict {
                keys,
                vals,
                val_nulls,
            } => keys
                .index_at(row)
                .filter(|&idx| val_nulls.is_none_or(|n| n.is_valid(idx)))
                .map_or(0, |idx| vals[idx]),
        }
    }
}

enum StrColHash<'a> {
    Dict(DictKeys<'a>, &'a [u128]),
    Plain(&'a StringArray),
}

impl<'a> StrColHash<'a> {
    fn try_new(col: &'a ArrayRef, buf: &'a mut Vec<u128>) -> Result<Self, PdataError> {
        if let Some((keys, vals)) = downcast_dict::<StringArray>(col) {
            fill_bytes_hashes(
                vals.len(),
                vals.nulls(),
                |i| vals.value(i).as_bytes(),
                buf,
                xxh3_128,
            );
            return Ok(Self::Dict(keys, buf.as_slice()));
        }
        if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
            return Ok(Self::Plain(arr));
        }
        Err(PdataError::UnsupportedStringColumnType {
            data_type: col.data_type().clone(),
        })
    }

    #[inline(always)]
    fn hash_at(&self, row: usize, default_hash: u128) -> u128 {
        match self {
            Self::Dict(keys, hashes) => keys.index_at(row).map_or(default_hash, |i| hashes[i]),
            Self::Plain(arr) => {
                if arr.is_valid(row) {
                    xxh3_128(arr.value(row).as_bytes())
                } else {
                    default_hash
                }
            }
        }
    }
}

/// Pre-hashes dictionary-encoded binary columns once per batch (keeping `RowHasher`
/// immutable and per-row lookups O(1)), while hashing plain binary arrays per row.
enum BytesColHash<'a> {
    Dict(DictKeys<'a>, &'a [u128]),
    Plain(ByteArrayAccessor<'a>),
}

impl<'a> BytesColHash<'a> {
    fn try_new(
        col: &'a ArrayRef,
        buf: &'a mut Vec<u128>,
        hash_fn: impl Fn(&[u8]) -> u128,
    ) -> Result<Self, PdataError> {
        let acc = ByteArrayAccessor::try_new(col)?;
        match acc {
            ByteArrayAccessor::Binary(MaybeDictArrayAccessor::Dictionary8(d)) => {
                let vals = d.values();
                fill_bytes_hashes(vals.len(), vals.nulls(), |i| vals.value(i), buf, hash_fn);
                Ok(Self::Dict(
                    DictKeys::U8(d.inner().keys().values().as_ref(), d.inner().keys().nulls()),
                    buf.as_slice(),
                ))
            }
            ByteArrayAccessor::Binary(MaybeDictArrayAccessor::Dictionary16(d)) => {
                let vals = d.values();
                fill_bytes_hashes(vals.len(), vals.nulls(), |i| vals.value(i), buf, hash_fn);
                Ok(Self::Dict(
                    DictKeys::U16(d.inner().keys().values().as_ref(), d.inner().keys().nulls()),
                    buf.as_slice(),
                ))
            }
            ByteArrayAccessor::FixedSizeBinary(MaybeDictArrayAccessor::Dictionary8(d)) => {
                let vals = d.values();
                fill_bytes_hashes(vals.len(), vals.nulls(), |i| vals.value(i), buf, hash_fn);
                Ok(Self::Dict(
                    DictKeys::U8(d.inner().keys().values().as_ref(), d.inner().keys().nulls()),
                    buf.as_slice(),
                ))
            }
            ByteArrayAccessor::FixedSizeBinary(MaybeDictArrayAccessor::Dictionary16(d)) => {
                let vals = d.values();
                fill_bytes_hashes(vals.len(), vals.nulls(), |i| vals.value(i), buf, hash_fn);
                Ok(Self::Dict(
                    DictKeys::U16(d.inner().keys().values().as_ref(), d.inner().keys().nulls()),
                    buf.as_slice(),
                ))
            }
            native => Ok(Self::Plain(native)),
        }
    }

    #[inline(always)]
    fn hash_at(&self, row: usize, default_hash: u128, hash_fn: impl FnOnce(&[u8]) -> u128) -> u128 {
        match self {
            Self::Dict(keys, hashes) => keys.index_at(row).map_or(default_hash, |i| hashes[i]),
            Self::Plain(acc) => acc.slice_at(row).map_or(default_hash, hash_fn),
        }
    }
}

fn fill_bytes_hashes<'a>(
    len: usize,
    nulls: Option<&NullBuffer>,
    value_at: impl Fn(usize) -> &'a [u8],
    out: &mut Vec<u128>,
    hash_fn: impl Fn(&[u8]) -> u128,
) {
    out.clear();
    out.reserve(len);
    let empty_hash = xxh3_128(b"");
    for i in 0..len {
        let h = if nulls.is_none_or(|n| n.is_valid(i)) {
            hash_fn(value_at(i))
        } else {
            empty_hash
        };
        out.push(h);
    }
}

/// Normalize `(metric_type, aggregation_temporality, is_monotonic)` to match
/// OpenTelemetry Metrics Data Model stream identity (and
/// `temporal_reaggregation_processor::identity`):
/// - `Sum`: preserves `aggregation_temporality` and `is_monotonic`.
/// - `Histogram` and `ExponentialHistogram`: preserves `aggregation_temporality`
///   and normalizes `is_monotonic` to `true`.
/// - `Gauge`, `Summary`, and other types: normalizes `aggregation_temporality` to
///   `0` (`Unspecified`) and `is_monotonic` to `false`.
#[inline]
#[must_use]
pub fn normalize_metric_type_info(
    metric_type: u8,
    aggregation_temporality: i32,
    is_monotonic: bool,
) -> (u8, u8, bool) {
    match MetricType::try_from(metric_type) {
        Ok(MetricType::Sum) => (
            metric_type,
            u8::try_from(aggregation_temporality).unwrap_or(0),
            is_monotonic,
        ),
        Ok(MetricType::Histogram | MetricType::ExponentialHistogram) => (
            metric_type,
            u8::try_from(aggregation_temporality).unwrap_or(0),
            true,
        ),
        _ => (metric_type, 0, false),
    }
}

/// Pre-hashed metric-level identity components (resource, instrumentation scope,
/// and metric descriptor), excluding data-point attributes.
///
/// Aligns with the OpenTelemetry Metrics Data Model stream identity definition:
/// resource attributes, scope name/version/attributes, metric name, unit, metric
/// type, normalized monotonicity, and normalized aggregation temporality.
/// Non-identifying metadata (`description`, `schema_url`, `Metric.metadata`) is
/// intentionally excluded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricIdentityHashes {
    /// 128-bit multiset hash of resource attributes.
    pub resource_attrs: AttrHash,
    /// 128-bit multiset hash of instrumentation scope attributes.
    pub scope_attrs: AttrHash,
    /// 128-bit `xxh3_128` hash of scope name (`xxh3_128(b"")` when absent).
    pub scope_name_hash: u128,
    /// 128-bit `xxh3_128` hash of scope version (`xxh3_128(b"")` when absent).
    pub scope_version_hash: u128,
    /// 128-bit `xxh3_128` hash of metric name (`xxh3_128(b"")` when absent).
    pub metric_name_hash: u128,
    /// 128-bit `xxh3_128` hash of metric unit (`xxh3_128(b"")` when absent).
    pub metric_unit_hash: u128,
    /// OTAP `MetricType` discriminant.
    pub metric_type: u8,
    /// OTAP `AggregationTemporality` discriminant (normalized by [`mix_metric_identity`]).
    pub aggregation_temporality: i32,
    /// Sum monotonicity flag (normalized by [`mix_metric_identity`]).
    pub is_monotonic: bool,
}

impl MetricIdentityHashes {
    /// Construct [`MetricIdentityHashes`] from plain string fields and precomputed
    /// resource/scope attribute hashes.
    #[inline]
    #[must_use]
    pub fn from_strs(
        resource_attrs: AttrHash,
        scope_name: &str,
        scope_version: &str,
        scope_attrs: AttrHash,
        name: &str,
        unit: &str,
        metric_type: u8,
        aggregation_temporality: i32,
        is_monotonic: bool,
    ) -> Self {
        Self {
            resource_attrs,
            scope_attrs,
            scope_name_hash: xxh3_128(scope_name.as_bytes()),
            scope_version_hash: xxh3_128(scope_version.as_bytes()),
            metric_name_hash: xxh3_128(name.as_bytes()),
            metric_unit_hash: xxh3_128(unit.as_bytes()),
            metric_type,
            aggregation_temporality,
            is_monotonic,
        }
    }
}

/// Mix resource attributes, instrumentation scope (name, version, attributes),
/// and metric descriptor fields (name, unit, metric type, normalized aggregation
/// temporality and monotonicity) into a stable 128-bit metric identity hash.
#[inline]
#[must_use]
pub fn mix_metric_identity(fields: &MetricIdentityHashes) -> AttrHash {
    let (metric_type, temporality, is_monotonic) = normalize_metric_type_info(
        fields.metric_type,
        fields.aggregation_temporality,
        fields.is_monotonic,
    );
    let mut buf = [0u8; 99];
    buf[0..8].copy_from_slice(&fields.resource_attrs[0].to_le_bytes());
    buf[8..16].copy_from_slice(&fields.resource_attrs[1].to_le_bytes());
    buf[16..24].copy_from_slice(&fields.scope_attrs[0].to_le_bytes());
    buf[24..32].copy_from_slice(&fields.scope_attrs[1].to_le_bytes());
    buf[32..48].copy_from_slice(&fields.scope_name_hash.to_le_bytes());
    buf[48..64].copy_from_slice(&fields.scope_version_hash.to_le_bytes());
    buf[64..80].copy_from_slice(&fields.metric_name_hash.to_le_bytes());
    buf[80..96].copy_from_slice(&fields.metric_unit_hash.to_le_bytes());
    buf[96] = metric_type;
    buf[97] = temporality;
    buf[98] = u8::from(is_monotonic);
    let h = xxh3_128(&buf);
    [h as u64, (h >> 64) as u64]
}

/// Mix a metric-level identity hash (from [`mix_metric_identity`]) and a
/// datapoint attribute multiset hash into a stable 128-bit `(lo, hi)` series
/// identity.
#[inline]
#[must_use]
pub fn mix_series_hash(metric: AttrHash, dp: AttrHash) -> (u64, u64) {
    let mut buf = [0u8; 32];
    buf[0..8].copy_from_slice(&metric[0].to_le_bytes());
    buf[8..16].copy_from_slice(&metric[1].to_le_bytes());
    buf[16..24].copy_from_slice(&dp[0].to_le_bytes());
    buf[24..32].copy_from_slice(&dp[1].to_le_bytes());
    let h = xxh3_128(&buf);
    (h as u64, (h >> 64) as u64)
}

/// Reusable columnar hasher for OTAP `UnivariateMetrics` metric-level identities.
///
/// Pre-hashes dictionary string columns (`name`, `unit`, `scope.name`,
/// `scope.version`) and resource/scope attribute tables once per batch, storing
/// each selected metric's 128-bit [`AttrHash`] indexed by `UnivariateMetrics.id`.
/// Callers must ensure transport-optimized IDs are decoded to plain encoding first.
#[derive(Debug, Default)]
pub struct MetricIdentityHasher {
    res_attr_hasher: AttrHasher,
    scope_attr_hasher: AttrHasher,
    name_dict_hashes: Vec<u128>,
    unit_dict_hashes: Vec<u128>,
    scope_name_dict_hashes: Vec<u128>,
    scope_ver_dict_hashes: Vec<u128>,
    metric_hashes: Vec<Option<AttrHash>>,
    populated_ids: Vec<u16>,
}

impl MetricIdentityHasher {
    /// Clear all populated metric hashes while retaining backing allocations.
    pub fn clear(&mut self) {
        for id in self.populated_ids.drain(..) {
            self.metric_hashes[id as usize] = None;
        }
    }

    /// Return `true` when no metric rows were populated in the last [`Self::populate`] call.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.populated_ids.is_empty()
    }

    /// Return the 128-bit metric identity hash for `metric_id`, or `None` if absent
    /// or filtered out by `metric_mask`.
    #[inline]
    #[must_use]
    pub fn get(&self, metric_id: u16) -> Option<AttrHash> {
        self.metric_hashes
            .get(metric_id as usize)
            .copied()
            .flatten()
    }

    /// Populate metric-level identity hashes for `UnivariateMetrics` rows passing
    /// `metric_mask` (or all rows when `metric_mask` is `None`).
    pub fn populate(
        &mut self,
        records: &OtapArrowRecords,
        metric_mask: Option<&BooleanArray>,
    ) -> Result<(), PdataError> {
        self.clear();
        let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
            return Ok(());
        };
        let num_rows = metrics_rb.num_rows();
        if let Some(m) = metric_mask
            && m.len() != num_rows
        {
            return Err(PdataError::ColumnLengthMismatch {
                source: ArrowError::InvalidArgumentError(format!(
                    "metric_mask length {} does not match UnivariateMetrics rows {}",
                    m.len(),
                    num_rows
                )),
            });
        }
        if num_rows == 0 || metric_mask.is_some_and(|m| m.true_count() == 0) {
            return Ok(());
        }

        let id_arr = get_required_array(metrics_rb, consts::ID)?;
        let m_ids = id_arr
            .as_any()
            .downcast_ref::<UInt16Array>()
            .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
                name: consts::ID.into(),
                actual: id_arr.data_type().clone(),
                expect: DataType::UInt16,
            })?;
        let type_arr = get_required_array(metrics_rb, consts::METRIC_TYPE)?;
        let m_types = type_arr
            .as_any()
            .downcast_ref::<UInt8Array>()
            .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
                name: consts::METRIC_TYPE.into(),
                actual: type_arr.data_type().clone(),
                expect: DataType::UInt8,
            })?;

        let m_names = StrColHash::try_new(
            get_required_array(metrics_rb, consts::NAME)?,
            &mut self.name_dict_hashes,
        )?;
        let m_units = metrics_rb
            .column_by_name(consts::UNIT)
            .map(|c| StrColHash::try_new(c, &mut self.unit_dict_hashes))
            .transpose()?;
        let m_temps = metrics_rb
            .column_by_name(consts::AGGREGATION_TEMPORALITY)
            .map(MaybeDictArrayAccessor::<Int32Array>::try_new)
            .transpose()?;
        let m_monos = metrics_rb
            .column_by_name(consts::IS_MONOTONIC)
            .map(|c| {
                c.as_any().downcast_ref::<BooleanArray>().ok_or_else(|| {
                    PdataError::ColumnDataTypeMismatch {
                        name: consts::IS_MONOTONIC.into(),
                        actual: c.data_type().clone(),
                        expect: DataType::Boolean,
                    }
                })
            })
            .transpose()?;

        let res_struct = metrics_rb
            .column_by_name(consts::RESOURCE)
            .and_then(|c| c.as_any().downcast_ref::<StructArray>());
        let res_ids = res_struct
            .and_then(|s| s.column_by_name(consts::ID))
            .and_then(|c| c.as_any().downcast_ref::<UInt16Array>());
        if res_ids.is_some() {
            self.res_attr_hasher
                .populate::<UInt16Type>(records.get(ArrowPayloadType::ResourceAttrs))?;
        }

        let scope_struct = metrics_rb
            .column_by_name(consts::SCOPE)
            .and_then(|c| c.as_any().downcast_ref::<StructArray>());
        let scope_ids = scope_struct
            .and_then(|s| s.column_by_name(consts::ID))
            .and_then(|c| c.as_any().downcast_ref::<UInt16Array>());
        let scope_names = scope_struct
            .and_then(|s| s.column_by_name(consts::NAME))
            .map(|c| StrColHash::try_new(c, &mut self.scope_name_dict_hashes))
            .transpose()?;
        let scope_versions = scope_struct
            .and_then(|s| s.column_by_name(consts::VERSION))
            .map(|c| StrColHash::try_new(c, &mut self.scope_ver_dict_hashes))
            .transpose()?;
        if scope_ids.is_some() {
            self.scope_attr_hasher
                .populate::<UInt16Type>(records.get(ArrowPayloadType::ScopeAttrs))?;
        }

        let empty_str_hash = xxh3_128(b"");
        for row in 0..num_rows {
            if metric_mask.is_some_and(|m| !m.is_valid(row) || !m.value(row))
                || !m_ids.is_valid(row)
            {
                continue;
            }
            let metric_id = m_ids.value(row);
            let idx = metric_id as usize;

            let resource_attrs = if res_struct.is_none_or(|s| s.is_valid(row))
                && let Some(r_ids) = res_ids
                && r_ids.is_valid(row)
            {
                self.res_attr_hasher.get(u32::from(r_ids.value(row)))
            } else {
                [0, 0]
            };

            let scope_valid = scope_struct.is_some_and(|s| s.is_valid(row));
            let scope_attrs = if scope_valid
                && let Some(s_ids) = scope_ids
                && s_ids.is_valid(row)
            {
                self.scope_attr_hasher.get(u32::from(s_ids.value(row)))
            } else {
                [0, 0]
            };
            let scope_name_hash = if scope_valid {
                scope_names
                    .as_ref()
                    .map_or(empty_str_hash, |c| c.hash_at(row, empty_str_hash))
            } else {
                empty_str_hash
            };
            let scope_version_hash = if scope_valid {
                scope_versions
                    .as_ref()
                    .map_or(empty_str_hash, |c| c.hash_at(row, empty_str_hash))
            } else {
                empty_str_hash
            };

            let metric_name_hash = m_names.hash_at(row, empty_str_hash);
            let metric_unit_hash = m_units
                .as_ref()
                .map_or(empty_str_hash, |c| c.hash_at(row, empty_str_hash));
            let metric_type = if m_types.is_valid(row) {
                m_types.value(row)
            } else {
                0
            };
            let aggregation_temporality =
                m_temps.as_ref().and_then(|c| c.value_at(row)).unwrap_or(0);
            let is_monotonic = m_monos
                .and_then(|c| c.is_valid(row).then(|| c.value(row)))
                .unwrap_or(false);

            let hash = mix_metric_identity(&MetricIdentityHashes {
                resource_attrs,
                scope_attrs,
                scope_name_hash,
                scope_version_hash,
                metric_name_hash,
                metric_unit_hash,
                metric_type,
                aggregation_temporality,
                is_monotonic,
            });
            if idx >= self.metric_hashes.len() {
                let next_len = (idx + 1).next_power_of_two().min(DENSE_ID_LIMIT);
                self.metric_hashes.resize(next_len, None);
            }
            self.metric_hashes[idx] = Some(hash);
            self.populated_ids.push(metric_id);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{BinaryArray, UInt16Array, UInt32Array};
    use arrow::datatypes::{Field, Schema, UInt16Type, UInt32Type};
    use std::sync::Arc;

    fn make_attr_batch(columns: Vec<(&str, ArrayRef)>) -> RecordBatch {
        let fields: Vec<Field> = columns
            .iter()
            .map(|(name, arr)| Field::new(*name, arr.data_type().clone(), true))
            .collect();
        let arrays: Vec<ArrayRef> = columns.into_iter().map(|(_, a)| a).collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("valid attr batch")
    }

    fn dict_u8_str(keys: Vec<Option<u8>>, values: Vec<Option<&str>>) -> ArrayRef {
        let keys = UInt8Array::from(keys);
        let vals = Arc::new(StringArray::from(values));
        Arc::new(DictionaryArray::<UInt8Type>::try_new(keys, vals).expect("u8 str dict"))
    }

    fn dict_u16_str(keys: Vec<Option<u16>>, values: Vec<Option<&str>>) -> ArrayRef {
        let keys = UInt16Array::from(keys);
        let vals = Arc::new(StringArray::from(values));
        Arc::new(DictionaryArray::<UInt16Type>::try_new(keys, vals).expect("u16 str dict"))
    }

    fn dict_u8_i64(keys: Vec<Option<u8>>, values: Vec<Option<i64>>) -> ArrayRef {
        let keys = UInt8Array::from(keys);
        let vals = Arc::new(Int64Array::from(values));
        Arc::new(DictionaryArray::<UInt8Type>::try_new(keys, vals).expect("u8 i64 dict"))
    }

    fn dict_u16_i64(keys: Vec<Option<u16>>, values: Vec<Option<i64>>) -> ArrayRef {
        let keys = UInt16Array::from(keys);
        let vals = Arc::new(Int64Array::from(values));
        Arc::new(DictionaryArray::<UInt16Type>::try_new(keys, vals).expect("u16 i64 dict"))
    }

    /// Scenario: Attribute rows are encoded with plain arrays, U8/U16 dictionaries, and
    /// omitted default value columns across scalar types (Str, Int, Double, Bool, Bytes, Empty).
    /// Guarantees: AttrHasher produces identical hashes regardless of column encoding or row
    /// order, distinguishes distinct value types/values, and resets state across populate calls.
    #[test]
    fn attr_hasher_encoding_order_independence_and_reuse() {
        let plain_rb = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 0, 1, 1, 2, 2])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec![
                    "k_str", "k_int", "k_dbl", "k_bool", "k_bytes", "k_empty",
                ])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Empty as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_STR,
                Arc::new(StringArray::from(vec![
                    Some("hello"),
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_INT,
                Arc::new(Int64Array::from(vec![
                    None,
                    Some(42),
                    None,
                    None,
                    None,
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_DOUBLE,
                Arc::new(Float64Array::from(vec![
                    None,
                    None,
                    Some(3.5),
                    None,
                    None,
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_BOOL,
                Arc::new(BooleanArray::from(vec![
                    None,
                    None,
                    None,
                    Some(true),
                    None,
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_BYTES,
                Arc::new(BinaryArray::from(vec![
                    None,
                    None,
                    None,
                    None,
                    Some(b"bin".as_slice()),
                    None,
                ])),
            ),
        ]);

        // Reversed row order for parent 0 and dictionary-encoded keys/str/int.
        let dict_rb = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0, 0]))),
            (
                consts::ATTRIBUTE_KEY,
                dict_u8_str(vec![Some(1), Some(0)], vec![Some("k_str"), Some("k_int")]),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Int as u8,
                    AttributeValueType::Str as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_STR,
                dict_u16_str(vec![None, Some(0)], vec![Some("hello"), None]),
            ),
            (
                consts::ATTRIBUTE_INT,
                dict_u8_i64(vec![Some(0), None], vec![Some(42), None]),
            ),
        ]);

        let mut h_plain = AttrHasher::default();
        h_plain
            .populate::<UInt16Type>(Some(&plain_rb))
            .expect("plain");

        let mut h_dict = AttrHasher::default();
        h_dict.populate::<UInt16Type>(Some(&dict_rb)).expect("dict");

        assert_eq!(h_plain.get(0), h_dict.get(0));
        assert_ne!(h_plain.get(0), [0, 0]);
        assert_ne!(h_plain.get(1), [0, 0]);
        assert_ne!(h_plain.get(2), [0, 0]);
        assert_eq!(h_plain.get(99), [0, 0]);

        // U16 int dictionary and omitted default value columns hash identically to explicit defaults.
        let defaults_omitted = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 0, 0, 0, 0])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["s", "i", "d", "b", "raw"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Bytes as u8,
                ])),
            ),
        ]);
        let defaults_explicit = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 0, 0, 0, 0])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["s", "i", "d", "b", "raw"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Bytes as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_STR,
                Arc::new(StringArray::from(vec![Some(""), None, None, None, None])),
            ),
            (
                consts::ATTRIBUTE_INT,
                dict_u16_i64(vec![None, Some(0), None, None, None], vec![Some(0)]),
            ),
            (
                consts::ATTRIBUTE_DOUBLE,
                Arc::new(Float64Array::from(vec![None, None, Some(0.0), None, None])),
            ),
            (
                consts::ATTRIBUTE_BOOL,
                Arc::new(BooleanArray::from(vec![
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_BYTES,
                Arc::new(BinaryArray::from(vec![
                    None,
                    None,
                    None,
                    None,
                    Some(b"".as_slice()),
                ])),
            ),
        ]);
        h_plain
            .populate::<UInt16Type>(Some(&defaults_omitted))
            .expect("omitted");
        h_dict
            .populate::<UInt16Type>(Some(&defaults_explicit))
            .expect("explicit");
        assert_eq!(h_plain.get(0), h_dict.get(0));
        // Previously populated parent ID 1 was cleared on reuse.
        assert_eq!(h_plain.get(1), [0, 0]);

        // Passing None or an empty batch clears all accumulated hashes.
        h_plain.populate::<UInt16Type>(None).expect("none");
        assert_eq!(h_plain.get(0), [0, 0]);

        let empty_rb = RecordBatch::new_empty(plain_rb.schema());
        h_dict
            .populate::<UInt16Type>(Some(&empty_rb))
            .expect("empty");
        assert_eq!(h_dict.get(0), [0, 0]);
    }

    /// Scenario: Attribute batch uses sparse u32 parent IDs above DENSE_ID_LIMIT, nullable
    /// parent IDs, nullable keys/types, and dictionary-encoded parent IDs.
    /// Guarantees: Dense and sparse accumulators both return accurate hashes, null parent IDs
    /// are skipped, and mismatched column types return PdataError.
    #[test]
    fn attr_hasher_sparse_ids_nulls_and_error_handling() {
        let sparse_id = (DENSE_ID_LIMIT as u32) + 42;
        let dict_pids = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), None, Some(1)]),
            Arc::new(UInt32Array::from(vec![sparse_id, 5])),
        )
        .expect("dict pids");

        let rb = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(dict_pids)),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec![Some("env"), Some("ignored"), None])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    Some(AttributeValueType::Str as u8),
                    Some(AttributeValueType::Str as u8),
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_STR,
                Arc::new(StringArray::from(vec![Some("prod"), Some("drop"), None])),
            ),
        ]);

        let mut hasher = AttrHasher::default();
        hasher.populate::<UInt32Type>(Some(&rb)).expect("sparse");
        assert_ne!(hasher.get(sparse_id), [0, 0]);
        assert_eq!(hasher.get(sparse_id + 1), [0, 0]);
        assert_ne!(hasher.get(5), [0, 0]);

        // Clearing resets sparse entries as well as dense entries.
        hasher.populate::<UInt32Type>(None).expect("clear");
        assert_eq!(hasher.get(sparse_id), [0, 0]);
        assert_eq!(hasher.get(5), [0, 0]);

        // Wrong type on ATTRIBUTE_TYPE, ATTRIBUTE_KEY, and ATTRIBUTE_INT surfaces errors.
        let bad_type = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0]))),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["k"])),
            ),
            (consts::ATTRIBUTE_TYPE, Arc::new(Int64Array::from(vec![1]))),
        ]);
        assert!(hasher.populate::<UInt16Type>(Some(&bad_type)).is_err());

        let bad_key = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0]))),
            (consts::ATTRIBUTE_KEY, Arc::new(Int64Array::from(vec![1]))),
            (consts::ATTRIBUTE_TYPE, Arc::new(UInt8Array::from(vec![1]))),
        ]);
        assert!(hasher.populate::<UInt16Type>(Some(&bad_key)).is_err());

        let bad_int = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0]))),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["k"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![AttributeValueType::Int as u8])),
            ),
            (
                consts::ATTRIBUTE_INT,
                Arc::new(StringArray::from(vec!["not_int"])),
            ),
        ]);
        assert!(hasher.populate::<UInt16Type>(Some(&bad_int)).is_err());
    }

    /// Scenario: Serialized CBOR Map and Slice attributes contain reordered map entries,
    /// ordered arrays, definite and indefinite encodings, tags, floats (f16/f32/f64), simple
    /// values, malformed payloads, and excessive nesting.
    /// Guarantees: Reordered maps and equivalent definite/indefinite CBOR encodings produce
    /// identical hashes, array order and value types stay distinct, and malformed or too-deep
    /// CBOR falls back deterministically to raw xxh3_128 without panicking.
    #[test]
    fn attr_hasher_cbor_maps_arrays_scalars_and_fallbacks() {
        // Definite map {"a": 1, "b": -2} vs reordered {"b": -2, "a": 1} vs indefinite map.
        let map_ab = vec![0xa2, 0x61, b'a', 0x01, 0x61, b'b', 0x21];
        let map_ba = vec![0xa2, 0x61, b'b', 0x21, 0x61, b'a', 0x01];
        let map_indef = vec![0xbf, 0x61, b'b', 0x21, 0x61, b'a', 0x01, 0xff];
        assert_eq!(hash_cbor_bytes(&map_ab), hash_cbor_bytes(&map_ba));
        assert_eq!(hash_cbor_bytes(&map_ab), hash_cbor_bytes(&map_indef));

        // Definite array [1, 2] matches indefinite array [1, 2], but differs from [2, 1].
        let arr_12 = vec![0x82, 0x01, 0x02];
        let arr_12_indef = vec![0x9f, 0x01, 0x02, 0xff];
        let arr_21 = vec![0x82, 0x02, 0x01];
        assert_eq!(hash_cbor_bytes(&arr_12), hash_cbor_bytes(&arr_12_indef));
        assert_ne!(hash_cbor_bytes(&arr_12), hash_cbor_bytes(&arr_21));

        // Definite vs indefinite text and byte strings hash identically.
        let text_def = vec![0x64, b'a', b'b', b'c', b'd'];
        let text_indef = vec![0x7f, 0x62, b'a', b'b', 0x62, b'c', b'd', 0xff];
        assert_eq!(hash_cbor_bytes(&text_def), hash_cbor_bytes(&text_indef));

        let bytes_def = vec![0x42, 0x01, 0x02];
        let bytes_indef = vec![0x5f, 0x41, 0x01, 0x41, 0x02, 0xff];
        assert_eq!(hash_cbor_bytes(&bytes_def), hash_cbor_bytes(&bytes_indef));
        assert_ne!(hash_cbor_bytes(&text_def), hash_cbor_bytes(&bytes_def));

        // IEEE-754 f16, f32, and f64 representations of 1.5 normalize to the same hash.
        let f16_1_5 = vec![0xf9, 0x3e, 0x00];
        let mut f32_1_5 = vec![0xfa];
        f32_1_5.extend_from_slice(&1.5f32.to_be_bytes());
        let mut f64_1_5 = vec![0xfb];
        f64_1_5.extend_from_slice(&1.5f64.to_be_bytes());
        assert_eq!(hash_cbor_bytes(&f16_1_5), hash_cbor_bytes(&f32_1_5));
        assert_eq!(hash_cbor_bytes(&f32_1_5), hash_cbor_bytes(&f64_1_5));

        // Semantic tags and simple values (including 1-byte simple >= 32) produce distinct hashes.
        let tagged = vec![0xc1, 0x01];
        let untagged = vec![0x01];
        assert_ne!(hash_cbor_bytes(&tagged), hash_cbor_bytes(&untagged));
        assert_ne!(hash_cbor_bytes(&[0xf4]), hash_cbor_bytes(&[0xf5])); // false vs true
        assert_ne!(hash_cbor_bytes(&[0xf6]), hash_cbor_bytes(&[0xf8, 0x20])); // null vs simple(32)

        // Empty, malformed, forged-length, ill-formed simple (<32), and over-nested CBOR
        // fall back cleanly to raw xxh3_128.
        assert_eq!(hash_cbor_bytes(&[]), xxh3_128(b""));
        let malformed = vec![0xa2, 0x61, b'a'];
        assert_eq!(hash_cbor_bytes(&malformed), xxh3_128(&malformed));
        let bad_simple = vec![0xf8, 0x10];
        assert_eq!(hash_cbor_bytes(&bad_simple), xxh3_128(&bad_simple));
        let forged_arr = vec![0x9a, 0x00, 0x01, 0x00, 0x00];
        assert_eq!(hash_cbor_bytes(&forged_arr), xxh3_128(&forged_arr));
        let forged_map = vec![0xba, 0x00, 0x01, 0x00, 0x00];
        assert_eq!(hash_cbor_bytes(&forged_map), xxh3_128(&forged_map));
        let mut too_deep = vec![0x81; MAX_CBOR_DEPTH + 2];
        too_deep.push(0x00);
        assert_eq!(hash_cbor_bytes(&too_deep), xxh3_128(&too_deep));

        // Exercise MAP_TY / SLICE_TY path through AttrHasher::populate.
        let ser_rb = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0, 1]))),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["m", "m"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_SER,
                Arc::new(BinaryArray::from(vec![
                    Some(map_ab.as_slice()),
                    Some(map_ba.as_slice()),
                ])),
            ),
        ]);
        let mut hasher = AttrHasher::default();
        hasher.populate::<UInt16Type>(Some(&ser_rb)).expect("ser");
        assert_eq!(hasher.get(0), hasher.get(1));
    }

    /// Scenario: Dictionary-encoded ATTRIBUTE_SER and ATTRIBUTE_BYTES columns (Binary and
    /// FixedSizeBinary with U8 and U16 keys) share dictionary entries across multiple rows,
    /// include null keys and null dictionary values, and are reused across populate calls
    /// with different dictionaries (including sliced batches).
    /// Guarantees: BytesColHash pre-hashes each dictionary entry once per batch, refreshes on
    /// reuse, and produces the same hashes as plain columns and omitted default columns.
    #[test]
    fn attr_hasher_caches_dictionary_cbor_and_bytes_hashes() {
        use arrow::array::FixedSizeBinaryArray;

        // Verify BytesColHash::try_new invokes the hash function once per non-null dict entry.
        let sample_dict: ArrayRef = Arc::new(
            DictionaryArray::<UInt8Type>::try_new(
                UInt8Array::from(vec![Some(0), Some(0), Some(0), Some(1), None]),
                Arc::new(BinaryArray::from(vec![Some(b"abc".as_slice()), None])),
            )
            .expect("sample dict"),
        );
        let mut buf = Vec::new();
        let calls = std::cell::Cell::new(0usize);
        let col = BytesColHash::try_new(&sample_dict, &mut buf, |raw| {
            calls.set(calls.get() + 1);
            xxh3_128(raw)
        })
        .expect("bytes col hash");
        assert_eq!(calls.get(), 1);
        let empty = xxh3_128(b"");
        let h0 = col.hash_at(0, empty, xxh3_128);
        assert_eq!(h0, col.hash_at(1, empty, xxh3_128));
        assert_eq!(h0, col.hash_at(2, empty, xxh3_128));
        assert_eq!(col.hash_at(3, empty, xxh3_128), empty);
        assert_eq!(col.hash_at(4, empty, xxh3_128), empty);
        assert_eq!(calls.get(), 1);

        // Compare dictionary-encoded ATTRIBUTE_SER (U8 + U16) and ATTRIBUTE_BYTES against plain.
        let map_ab = vec![0xa2, 0x61, b'a', 0x01, 0x61, b'b', 0x21];
        let map_ba = vec![0xa2, 0x61, b'b', 0x21, 0x61, b'a', 0x01];
        let map_other = vec![0xa1, 0x61, b'z', 0x09];
        let arr_12 = vec![0x82, 0x01, 0x02];

        let dict_ser_u8 = Arc::new(
            DictionaryArray::<UInt8Type>::try_new(
                UInt8Array::from(vec![Some(0), Some(0), Some(1), Some(2), None, Some(3)]),
                Arc::new(BinaryArray::from(vec![
                    Some(map_ab.as_slice()),
                    Some(arr_12.as_slice()),
                    None,
                    Some(map_ba.as_slice()),
                ])),
            )
            .expect("u8 ser dict"),
        );
        let dict_bytes_u16 = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![None, None, None, None, None, None]),
                Arc::new(BinaryArray::from(vec![Some(b"payload".as_slice())])),
            )
            .expect("u16 bytes dict"),
        );
        let dict_ser_rb = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 1, 2, 3, 4, 5])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["m", "m", "s", "m", "m", "m"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Slice as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                ])),
            ),
            (consts::ATTRIBUTE_BYTES, dict_bytes_u16),
            (consts::ATTRIBUTE_SER, dict_ser_u8),
        ]);

        let plain_ser_rb = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 1, 2, 3, 4, 5])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["m", "m", "s", "m", "m", "m"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Slice as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_SER,
                Arc::new(BinaryArray::from(vec![
                    Some(map_ab.as_slice()),
                    Some(map_ab.as_slice()),
                    Some(arr_12.as_slice()),
                    None,
                    None,
                    Some(map_ba.as_slice()),
                ])),
            ),
        ]);

        let mut h_dict = AttrHasher::default();
        h_dict
            .populate::<UInt16Type>(Some(&dict_ser_rb))
            .expect("dict ser");
        let mut h_plain = AttrHasher::default();
        h_plain
            .populate::<UInt16Type>(Some(&plain_ser_rb))
            .expect("plain ser");

        for pid in 0..6u32 {
            assert_eq!(h_dict.get(pid), h_plain.get(pid), "mismatch for pid {pid}");
        }
        // Repeated dict entry 0 (pids 0, 1) and equivalent reordered map (pid 5) all match.
        assert_eq!(h_dict.get(0), h_dict.get(1));
        assert_eq!(h_dict.get(0), h_dict.get(5));
        // Null dict value (pid 3) and null dict key (pid 4) hash identically to empty CBOR.
        assert_eq!(h_dict.get(3), h_dict.get(4));
        assert_eq!(h_dict.ser_dict_hashes.len(), 4);

        // Omitted ATTRIBUTE_SER matches null dict key/value.
        let omitted_ser_rb = make_attr_batch(vec![
            (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0]))),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["m"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![AttributeValueType::Map as u8])),
            ),
        ]);
        let mut h_omitted = AttrHasher::default();
        h_omitted
            .populate::<UInt16Type>(Some(&omitted_ser_rb))
            .expect("omitted ser");
        assert_eq!(h_dict.get(3), h_omitted.get(0));

        // Sliced batch preserves exact dictionary key offsets.
        let sliced = dict_ser_rb.slice(1, 2);
        h_dict
            .populate::<UInt16Type>(Some(&sliced))
            .expect("sliced ser");
        assert_eq!(h_dict.get(1), h_plain.get(1));
        assert_eq!(h_dict.get(2), h_plain.get(2));

        // Reuse the same AttrHasher with a different dictionary at slot 0 and dictionary bytes.
        let batch2_dict = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 1, 2])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["m", "b", "b"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Map as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Bytes as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_SER,
                Arc::new(
                    DictionaryArray::<UInt16Type>::try_new(
                        UInt16Array::from(vec![Some(0), None, None]),
                        Arc::new(BinaryArray::from(vec![Some(map_other.as_slice())])),
                    )
                    .expect("u16 ser dict"),
                ),
            ),
            (
                consts::ATTRIBUTE_BYTES,
                Arc::new(
                    DictionaryArray::<UInt8Type>::try_new(
                        UInt8Array::from(vec![None, Some(0), Some(0)]),
                        Arc::new(BinaryArray::from(vec![Some(b"payload".as_slice())])),
                    )
                    .expect("u8 bytes dict"),
                ),
            ),
        ]);
        let batch2_plain = make_attr_batch(vec![
            (
                consts::PARENT_ID,
                Arc::new(UInt16Array::from(vec![0, 1, 2])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                Arc::new(StringArray::from(vec!["m", "b", "b"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Map as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Bytes as u8,
                ])),
            ),
            (
                consts::ATTRIBUTE_SER,
                Arc::new(BinaryArray::from(vec![
                    Some(map_other.as_slice()),
                    None,
                    None,
                ])),
            ),
            (
                consts::ATTRIBUTE_BYTES,
                Arc::new(BinaryArray::from(vec![
                    None,
                    Some(b"payload".as_slice()),
                    Some(b"payload".as_slice()),
                ])),
            ),
        ]);
        h_dict
            .populate::<UInt16Type>(Some(&batch2_dict))
            .expect("batch2 dict");
        h_plain
            .populate::<UInt16Type>(Some(&batch2_plain))
            .expect("batch2 plain");
        assert_eq!(h_dict.get(0), h_plain.get(0));
        assert_eq!(h_dict.get(1), h_plain.get(1));
        assert_eq!(h_dict.get(1), h_dict.get(2));
        assert_eq!(h_dict.ser_dict_hashes.len(), 1);
        assert_eq!(h_dict.bytes_dict_hashes.len(), 1);

        // FixedSizeBinary dictionary columns (U8 and U16) match plain FixedSizeBinary.
        let fsb_vals = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
            [Some(b"abcd"), None].into_iter(),
            4,
        )
        .expect("fsb vals");
        let fsb_u8 = Arc::new(
            DictionaryArray::<UInt8Type>::try_new(
                UInt8Array::from(vec![Some(0), Some(1)]),
                Arc::new(fsb_vals.clone()),
            )
            .expect("fsb u8 dict"),
        );
        let fsb_u16 = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![Some(0), Some(1)]),
                Arc::new(fsb_vals),
            )
            .expect("fsb u16 dict"),
        );
        let fsb_plain = Arc::new(
            FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                [Some(b"abcd"), None].into_iter(),
                4,
            )
            .expect("fsb plain"),
        );
        let make_fsb_rb = |col: ArrayRef| {
            make_attr_batch(vec![
                (consts::PARENT_ID, Arc::new(UInt16Array::from(vec![0, 1]))),
                (
                    consts::ATTRIBUTE_KEY,
                    Arc::new(StringArray::from(vec!["b", "b"])),
                ),
                (
                    consts::ATTRIBUTE_TYPE,
                    Arc::new(UInt8Array::from(vec![
                        AttributeValueType::Bytes as u8,
                        AttributeValueType::Bytes as u8,
                    ])),
                ),
                (consts::ATTRIBUTE_BYTES, col),
            ])
        };
        let rb_u8 = make_fsb_rb(fsb_u8);
        let rb_u16 = make_fsb_rb(fsb_u16);
        let rb_plain = make_fsb_rb(fsb_plain);
        let mut hu8 = AttrHasher::default();
        let mut hu16 = AttrHasher::default();
        let mut hp = AttrHasher::default();
        hu8.populate::<UInt16Type>(Some(&rb_u8)).expect("fsb u8");
        hu16.populate::<UInt16Type>(Some(&rb_u16)).expect("fsb u16");
        hp.populate::<UInt16Type>(Some(&rb_plain))
            .expect("fsb plain");
        assert_eq!(hu8.get(0), hp.get(0));
        assert_eq!(hu8.get(1), hp.get(1));
        assert_eq!(hu16.get(0), hp.get(0));
        assert_eq!(hu16.get(1), hp.get(1));
    }

    /// Scenario: Metric type info normalization is called for Sum, Histogram,
    /// ExponentialHistogram, Gauge, Summary, and unknown/out-of-range discriminants.
    /// Guarantees: Normalization matches OpenTelemetry Metrics Data Model and
    /// temporal_reaggregation_processor stream identity rules.
    #[test]
    fn normalize_metric_type_info_matches_otel_stream_identity() {
        assert_eq!(
            normalize_metric_type_info(MetricType::Sum as u8, 2, true),
            (MetricType::Sum as u8, 2, true)
        );
        assert_eq!(
            normalize_metric_type_info(MetricType::Sum as u8, 1, false),
            (MetricType::Sum as u8, 1, false)
        );
        assert_eq!(
            normalize_metric_type_info(MetricType::Sum as u8, -1, true),
            (MetricType::Sum as u8, 0, true)
        );
        assert_eq!(
            normalize_metric_type_info(MetricType::Histogram as u8, 2, false),
            (MetricType::Histogram as u8, 2, true)
        );
        assert_eq!(
            normalize_metric_type_info(MetricType::ExponentialHistogram as u8, 1, false),
            (MetricType::ExponentialHistogram as u8, 1, true)
        );
        assert_eq!(
            normalize_metric_type_info(MetricType::Gauge as u8, 2, true),
            (MetricType::Gauge as u8, 0, false)
        );
        assert_eq!(
            normalize_metric_type_info(MetricType::Summary as u8, 2, true),
            (MetricType::Summary as u8, 0, false)
        );
        assert_eq!(normalize_metric_type_info(99, 2, true), (99, 0, false));
    }

    /// Scenario: OTAP metrics batches vary one identifying field at a time across resource
    /// attributes, scope name/version/attributes, metric name, unit, metric type, monotonicity,
    /// and aggregation temporality, as well as non-identifying description.
    /// Guarantees: Every identifying dimension yields a distinct metric identity hash matching
    /// mix_metric_identity, while non-identifying description changes produce the same hash
    /// and metric_mask filters rows accurately.
    #[test]
    fn metric_identity_hasher_distinguishes_all_stream_identity_fields() {
        use crate::proto::OtlpProtoMessage;
        use crate::proto::opentelemetry::common::v1::{AnyValue, InstrumentationScope, KeyValue};
        use crate::proto::opentelemetry::metrics::v1::{
            AggregationTemporality, Gauge, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
            ScopeMetrics, Sum,
        };
        use crate::proto::opentelemetry::resource::v1::Resource;
        use crate::testing::round_trip::otlp_to_otap;

        let make_dp = || {
            NumberDataPoint::build()
                .time_unix_nano(1_000u64)
                .value_int(1)
                .finish()
        };

        let base_metric = Metric::build()
            .name("requests")
            .unit("1")
            .description("desc A")
            .data_sum(Sum::new(
                AggregationTemporality::Cumulative,
                true,
                vec![make_dp()],
            ))
            .finish();
        let diff_desc = Metric::build()
            .name("requests")
            .unit("1")
            .description("desc B")
            .data_sum(Sum::new(
                AggregationTemporality::Cumulative,
                true,
                vec![make_dp()],
            ))
            .finish();
        let diff_unit = Metric::build()
            .name("requests")
            .unit("ms")
            .data_sum(Sum::new(
                AggregationTemporality::Cumulative,
                true,
                vec![make_dp()],
            ))
            .finish();
        let diff_mono = Metric::build()
            .name("requests")
            .unit("1")
            .data_sum(Sum::new(
                AggregationTemporality::Cumulative,
                false,
                vec![make_dp()],
            ))
            .finish();
        let diff_temp = Metric::build()
            .name("requests")
            .unit("1")
            .data_sum(Sum::new(
                AggregationTemporality::Delta,
                true,
                vec![make_dp()],
            ))
            .finish();
        let diff_type = Metric::build()
            .name("requests")
            .unit("1")
            .data_gauge(Gauge::new(vec![make_dp()]))
            .finish();
        let diff_name = Metric::build()
            .name("errors")
            .unit("1")
            .data_sum(Sum::new(
                AggregationTemporality::Cumulative,
                true,
                vec![make_dp()],
            ))
            .finish();

        let scope_base = InstrumentationScope::build()
            .name("lib")
            .version("1.0")
            .attributes(vec![KeyValue::new("sk", AnyValue::new_string("v1"))])
            .finish();
        let scope_diff_name = InstrumentationScope::build()
            .name("other-lib")
            .version("1.0")
            .attributes(vec![KeyValue::new("sk", AnyValue::new_string("v1"))])
            .finish();
        let scope_diff_ver = InstrumentationScope::build()
            .name("lib")
            .version("2.0")
            .attributes(vec![KeyValue::new("sk", AnyValue::new_string("v1"))])
            .finish();
        let scope_diff_attr = InstrumentationScope::build()
            .name("lib")
            .version("1.0")
            .attributes(vec![KeyValue::new("sk", AnyValue::new_string("v2"))])
            .finish();

        let res_a = Resource::build()
            .attributes(vec![KeyValue::new("svc", AnyValue::new_string("a"))])
            .finish();
        let res_b = Resource::build()
            .attributes(vec![KeyValue::new("svc", AnyValue::new_string("b"))])
            .finish();

        let md = MetricsData::new(vec![
            ResourceMetrics::new(
                res_a,
                vec![
                    ScopeMetrics::new(
                        scope_base.clone(),
                        vec![
                            base_metric.clone(),
                            diff_desc,
                            diff_unit,
                            diff_mono,
                            diff_temp,
                            diff_type,
                            diff_name,
                        ],
                    ),
                    ScopeMetrics::new(scope_diff_name, vec![base_metric.clone()]),
                    ScopeMetrics::new(scope_diff_ver, vec![base_metric.clone()]),
                    ScopeMetrics::new(scope_diff_attr, vec![base_metric.clone()]),
                ],
            ),
            ResourceMetrics::new(
                res_b,
                vec![ScopeMetrics::new(scope_base, vec![base_metric])],
            ),
        ]);

        let mut records = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        records.decode_transport_optimized_ids().expect("decode");

        let mut hasher = MetricIdentityHasher::default();
        hasher.populate(&records, None).expect("populate");
        assert!(!hasher.is_empty());

        let metrics_rb = records
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("metrics");
        let m_ids = metrics_rb
            .column_by_name(consts::ID)
            .expect("id")
            .as_any()
            .downcast_ref::<UInt16Array>()
            .expect("u16");
        let hashes: Vec<AttrHash> = (0..metrics_rb.num_rows())
            .map(|r| hasher.get(m_ids.value(r)).expect("metric hash"))
            .collect();
        assert_eq!(hashes.len(), 11);

        // Row 0 (base) and row 1 (diff_desc) differ only in non-identifying description.
        assert_eq!(hashes[0], hashes[1]);

        // Rows 0 and 2..11 each differ in a distinct identifying field.
        let distinct_indices = [0, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        for (i, &a) in distinct_indices.iter().enumerate() {
            for &b in &distinct_indices[(i + 1)..] {
                assert_ne!(
                    hashes[a], hashes[b],
                    "expected distinct hashes for rows {a} and {b}"
                );
            }
        }

        // Verify direct mix_metric_identity matches the columnar hasher for row 0.
        let mut res_h = AttrHasher::default();
        res_h
            .populate::<UInt16Type>(records.get(ArrowPayloadType::ResourceAttrs))
            .expect("res");
        let mut scope_h = AttrHasher::default();
        scope_h
            .populate::<UInt16Type>(records.get(ArrowPayloadType::ScopeAttrs))
            .expect("scope");
        let res_id = metrics_rb
            .column_by_name(consts::RESOURCE)
            .expect("res")
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("struct")
            .column_by_name(consts::ID)
            .expect("res.id")
            .as_any()
            .downcast_ref::<UInt16Array>()
            .expect("u16")
            .value(0);
        let scope_id = metrics_rb
            .column_by_name(consts::SCOPE)
            .expect("scope")
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("struct")
            .column_by_name(consts::ID)
            .expect("scope.id")
            .as_any()
            .downcast_ref::<UInt16Array>()
            .expect("u16")
            .value(0);
        let direct = mix_metric_identity(&MetricIdentityHashes::from_strs(
            res_h.get(u32::from(res_id)),
            "lib",
            "1.0",
            scope_h.get(u32::from(scope_id)),
            "requests",
            "1",
            MetricType::Sum as u8,
            2,
            true,
        ));
        assert_eq!(hashes[0], direct);

        // Verify mix_series_hash mixes metric identity and datapoint attributes.
        let s_empty = mix_series_hash(direct, [0, 0]);
        let s_nonempty = mix_series_hash(direct, [1, 2]);
        assert_ne!(s_empty, s_nonempty);

        // Verify metric_mask filtering and length validation.
        let mut mask_vals = vec![false; metrics_rb.num_rows()];
        mask_vals[0] = true;
        let mask = BooleanArray::from(mask_vals);
        hasher.populate(&records, Some(&mask)).expect("masked");
        assert_eq!(hasher.get(m_ids.value(0)), Some(hashes[0]));
        assert_eq!(hasher.get(m_ids.value(2)), None);

        let all_false = BooleanArray::from(vec![false; metrics_rb.num_rows()]);
        hasher
            .populate(&records, Some(&all_false))
            .expect("all false");
        assert!(hasher.is_empty());

        let bad_mask = BooleanArray::from(vec![true]);
        assert!(hasher.populate(&records, Some(&bad_mask)).is_err());
    }
}
