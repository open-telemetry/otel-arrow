// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Order-independent 128-bit multiset attribute hashing over OTAP attribute
//! record batches (`AttrHasher`) and series-identity mixing (`mix_series_hash`).

use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, BooleanArray, DictionaryArray, Float64Array, Int64Array,
    PrimitiveArray, RecordBatch, StringArray, UInt8Array,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, UInt8Type, UInt16Type};
use hashbrown::HashMap;
use otel_arrow_dfe_pdata::arrays::{
    ByteArrayAccessor, MaybeDictArrayAccessor, NullableArrayAccessor, get_required_array,
};
use otel_arrow_dfe_pdata::error::Error as PdataError;
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::schema::consts;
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
    let mut cur = raw;
    match hash_cbor_item(&mut cur, 0) {
        Some(h) if cur.is_empty() => h,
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

#[inline]
fn cbor_read_u8(cur: &mut &[u8]) -> Option<u8> {
    let (&first, rest) = cur.split_first()?;
    *cur = rest;
    Some(first)
}

#[inline]
fn cbor_read_exact<'a>(cur: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if cur.len() < n {
        return None;
    }
    let (head, rest) = cur.split_at(n);
    *cur = rest;
    Some(head)
}

#[inline]
fn cbor_read_arg(cur: &mut &[u8], ai: u8) -> Option<u64> {
    match ai {
        0..=23 => Some(u64::from(ai)),
        24 => Some(u64::from(cbor_read_u8(cur)?)),
        25 => Some(u64::from(u16::from_be_bytes(
            cbor_read_exact(cur, 2)?.try_into().ok()?,
        ))),
        26 => Some(u64::from(u32::from_be_bytes(
            cbor_read_exact(cur, 4)?.try_into().ok()?,
        ))),
        27 => Some(u64::from_be_bytes(
            cbor_read_exact(cur, 8)?.try_into().ok()?,
        )),
        _ => None,
    }
}

fn cbor_hash_bytes_or_text(cur: &mut &[u8], major: u8, ai: u8) -> Option<u128> {
    if ai == 31 {
        let mut hasher = Xxh3::new();
        loop {
            let b = cbor_read_u8(cur)?;
            if b == 0xff {
                return Some(hasher.digest128());
            }
            if (b >> 5) != major || (b & 0x1f) == 31 {
                return None;
            }
            let len = usize::try_from(cbor_read_arg(cur, b & 0x1f)?).ok()?;
            hasher.update(cbor_read_exact(cur, len)?);
        }
    }
    let len = usize::try_from(cbor_read_arg(cur, ai)?).ok()?;
    Some(xxh3_128(cbor_read_exact(cur, len)?))
}

fn cbor_f16_to_f64(bits: u16) -> f64 {
    let sign = u64::from(bits >> 15) << 63;
    let exp = (bits >> 10) & 0x1f;
    let mant = u64::from(bits & 0x03ff);
    let f64_bits = match exp {
        0 if mant == 0 => sign,
        0 => {
            // Subnormal binary16: (-1)^s * mant * 2^-24.
            let val = (mant as f64) * f64::from_bits(0x3e70_0000_0000_0000);
            return if sign != 0 { -val } else { val };
        }
        0x1f => sign | (0x7ffu64 << 52) | (mant << 42),
        _ => sign | ((u64::from(exp) + (1023 - 15)) << 52) | (mant << 42),
    };
    f64::from_bits(f64_bits)
}

fn hash_cbor_item(cur: &mut &[u8], depth: usize) -> Option<u128> {
    if depth >= MAX_CBOR_DEPTH {
        return None;
    }
    let ib = cbor_read_u8(cur)?;
    let major = ib >> 5;
    let ai = ib & 0x1f;
    match major {
        0 => Some(mix_cbor_val(
            CBOR_TAG_UINT,
            mix_scalar(cbor_read_arg(cur, ai)?),
        )),
        1 => Some(mix_cbor_val(
            CBOR_TAG_NINT,
            mix_scalar(cbor_read_arg(cur, ai)?),
        )),
        2 => Some(mix_cbor_val(
            CBOR_TAG_BYTES,
            cbor_hash_bytes_or_text(cur, 2, ai)?,
        )),
        3 => Some(mix_cbor_val(
            CBOR_TAG_TEXT,
            cbor_hash_bytes_or_text(cur, 3, ai)?,
        )),
        4 => {
            let mut acc = mix_cbor_val(CBOR_TAG_ARRAY, 0);
            let mut count = 0u64;
            if ai == 31 {
                loop {
                    if cur.first() == Some(&0xff) {
                        *cur = &cur[1..];
                        break;
                    }
                    let elem = hash_cbor_item(cur, depth + 1)?;
                    let (lo, hi) = combine_kv(CBOR_TAG_SEQ_ELEM, acc ^ mix_scalar(count), elem);
                    acc = pair_to_u128(lo, hi);
                    count = count.checked_add(1)?;
                }
            } else {
                let len = cbor_read_arg(cur, ai)?;
                for i in 0..len {
                    let elem = hash_cbor_item(cur, depth + 1)?;
                    let (lo, hi) = combine_kv(CBOR_TAG_SEQ_ELEM, acc ^ mix_scalar(i), elem);
                    acc = pair_to_u128(lo, hi);
                }
                count = len;
            }
            Some(mix_cbor_val(CBOR_TAG_ARRAY, acc ^ mix_scalar(count)))
        }
        5 => {
            let (mut sum_lo, mut sum_hi) = (0u64, 0u64);
            let mut count = 0u64;
            if ai == 31 {
                loop {
                    if cur.first() == Some(&0xff) {
                        *cur = &cur[1..];
                        break;
                    }
                    let kh = hash_cbor_item(cur, depth + 1)?;
                    let vh = hash_cbor_item(cur, depth + 1)?;
                    let (lo, hi) = combine_kv(CBOR_TAG_MAP_ENTRY, kh, vh);
                    sum_lo = sum_lo.wrapping_add(lo);
                    sum_hi = sum_hi.wrapping_add(hi);
                    count = count.checked_add(1)?;
                }
            } else {
                let len = cbor_read_arg(cur, ai)?;
                for _ in 0..len {
                    let kh = hash_cbor_item(cur, depth + 1)?;
                    let vh = hash_cbor_item(cur, depth + 1)?;
                    let (lo, hi) = combine_kv(CBOR_TAG_MAP_ENTRY, kh, vh);
                    sum_lo = sum_lo.wrapping_add(lo);
                    sum_hi = sum_hi.wrapping_add(hi);
                }
                count = len;
            }
            let (lo, hi) = combine_kv(
                CBOR_TAG_MAP,
                mix_scalar(count),
                pair_to_u128(sum_lo, sum_hi),
            );
            Some(pair_to_u128(lo, hi))
        }
        6 => {
            let tag = cbor_read_arg(cur, ai)?;
            let inner = hash_cbor_item(cur, depth + 1)?;
            let (lo, hi) = combine_kv(CBOR_TAG_SEMANTIC, mix_scalar(tag), inner);
            Some(pair_to_u128(lo, hi))
        }
        7 => match ai {
            0..=23 => Some(mix_cbor_val(CBOR_TAG_SIMPLE, mix_scalar(u64::from(ai)))),
            24 => Some(mix_cbor_val(
                CBOR_TAG_SIMPLE,
                mix_scalar(u64::from(cbor_read_u8(cur)?)),
            )),
            25 => {
                let bits = u16::from_be_bytes(cbor_read_exact(cur, 2)?.try_into().ok()?);
                Some(mix_cbor_val(
                    CBOR_TAG_FLOAT,
                    mix_scalar(cbor_f16_to_f64(bits).to_bits()),
                ))
            }
            26 => {
                let bits = u32::from_be_bytes(cbor_read_exact(cur, 4)?.try_into().ok()?);
                let val = f64::from(f32::from_bits(bits));
                Some(mix_cbor_val(CBOR_TAG_FLOAT, mix_scalar(val.to_bits())))
            }
            27 => {
                let bits = u64::from_be_bytes(cbor_read_exact(cur, 8)?.try_into().ok()?);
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
    Fallback(MaybeDictArrayAccessor<'a, Int64Array>),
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
        Ok(Self::Fallback(
            MaybeDictArrayAccessor::<Int64Array>::try_new(col)?,
        ))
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
            Self::Fallback(acc) => acc.value_at(row).unwrap_or(0),
        }
    }
}

enum StrColHash<'a> {
    Dict(DictKeys<'a>, &'a [u128]),
    Plain(MaybeDictArrayAccessor<'a, StringArray>),
}

impl<'a> StrColHash<'a> {
    fn try_new(col: &'a ArrayRef, buf: &'a mut Vec<u128>) -> Result<Self, PdataError> {
        if let Some((keys, vals)) = downcast_dict::<StringArray>(col) {
            fill_str_hashes(vals, buf);
            return Ok(Self::Dict(keys, buf.as_slice()));
        }
        Ok(Self::Plain(MaybeDictArrayAccessor::<StringArray>::try_new(
            col,
        )?))
    }

    #[inline(always)]
    fn hash_at(&self, row: usize, default_hash: u128) -> u128 {
        match self {
            Self::Dict(keys, hashes) => keys.index_at(row).map_or(default_hash, |i| hashes[i]),
            Self::Plain(acc) => acc
                .str_at(row)
                .map_or(default_hash, |s| xxh3_128(s.as_bytes())),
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
