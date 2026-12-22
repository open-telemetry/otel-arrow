// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Order-independent 128-bit multiset attribute hashing over OTAP attribute
//! record batches (`AttrHasher`) and series-identity mixing (`mix_series_hash`).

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
use crate::schema::consts;
use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, BooleanArray, DictionaryArray, Float64Array, Int64Array,
    PrimitiveArray, RecordBatch, StringArray, UInt8Array,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, UInt8Type, UInt16Type};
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
                .map(ByteArrayAccessor::try_new)
                .transpose()?,
            sers: rb
                .column_by_name(consts::ATTRIBUTE_SER)
                .map(ByteArrayAccessor::try_new)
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
    bytes: Option<ByteArrayAccessor<'a>>,
    sers: Option<ByteArrayAccessor<'a>>,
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
            BYTES_TY => xxh3_128(
                self.bytes
                    .as_ref()
                    .and_then(|c| c.slice_at(row))
                    .unwrap_or(&[]),
            ),
            MAP_TY | SLICE_TY => hash_cbor_bytes(
                self.sers
                    .as_ref()
                    .and_then(|c| c.slice_at(row))
                    .unwrap_or(&[]),
            ),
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
            fill_str_hashes(vals, buf);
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

fn fill_str_hashes(vals: &StringArray, out: &mut Vec<u128>) {
    out.clear();
    out.reserve(vals.len());
    let empty_hash = xxh3_128(b"");
    let nulls = vals.nulls();
    for i in 0..vals.len() {
        let h = if nulls.is_none_or(|n| n.is_valid(i)) {
            xxh3_128(vals.value(i).as_bytes())
        } else {
            empty_hash
        };
        out.push(h);
    }
}

/// Mix a resource attribute hash, a metric name hash, and a datapoint attribute
/// hash into a stable 128-bit `(lo, hi)` series identity.
#[inline]
#[must_use]
pub fn mix_series_hash(res: AttrHash, metric_name_hash: u128, dp: AttrHash) -> (u64, u64) {
    let mut buf = [0u8; 48];
    buf[0..8].copy_from_slice(&res[0].to_le_bytes());
    buf[8..16].copy_from_slice(&res[1].to_le_bytes());
    buf[16..32].copy_from_slice(&metric_name_hash.to_le_bytes());
    buf[32..40].copy_from_slice(&dp[0].to_le_bytes());
    buf[40..48].copy_from_slice(&dp[1].to_le_bytes());
    let h = xxh3_128(&buf);
    (h as u64, (h >> 64) as u64)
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
}
