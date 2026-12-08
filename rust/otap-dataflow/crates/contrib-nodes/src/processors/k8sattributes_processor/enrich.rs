// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! OTAP Arrow batch enrichment logic for `k8sattributes_processor`.

use super::config::{PodAssociationConfig, PodAssociationSource};
use super::kubelet::{PodCacheSnapshot, parse_k8s_log_path};
use arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, RecordBatch, StructArray, UInt8Array, UInt16Array,
    make_array,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, Field, Schema};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{
    ByteArrayAccessor, Int64ArrayAccessor, MaybeDictArrayAccessor, NullableArrayAccessor,
    StringArrayAccessor,
};
use otel_arrow_dfe_pdata::encode::record::attributes::StrKeysAttributesRecordBatchBuilder;
use otel_arrow_dfe_pdata::otap::transform::transport_optimize::remove_transport_optimized_encodings;
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::{FieldExt, consts};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Outcome statistics from enriching one `OtapArrowRecords` batch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct EnrichmentStats {
    /// Number of distinct pod associations satisfied by the cache.
    pub(super) cache_hits: u64,
    /// Number of distinct pod associations that missed the cache.
    pub(super) cache_misses: u64,
}

#[derive(Debug, Default)]
struct ResourceLookupAttrs {
    namespace: Option<String>,
    pod_name: Option<String>,
    file_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PodKey {
    namespace: String,
    pod_name: String,
    container_name: Option<String>,
}

/// Enriches resource attributes on an `OtapArrowRecords` batch using cached kubelet metadata.
///
/// Works for Logs, Metrics, and Traces. When a batch (such as one emitted by `filelog`) mixes
/// records from multiple pods under a single `resource.id`, this function splits `resource.id`
/// per distinct pod and copies existing resource attributes so each record gets accurate metadata.
/// Unmatched or cache-missed records pass through untouched without dropping data.
pub(super) fn enrich_otap_batch(
    records: &mut OtapArrowRecords,
    snapshot: &PodCacheSnapshot,
    association: &PodAssociationConfig,
) -> Result<EnrichmentStats, EngineError> {
    let root_payload_type = records.root_payload_type();
    let Some(root_batch) = records.get(root_payload_type) else {
        return Ok(EnrichmentStats::default());
    };
    let num_rows = root_batch.num_rows();
    if num_rows == 0 {
        return Ok(EnrichmentStats::default());
    }

    // Decode transport-optimized (delta/quasi-delta) IDs on local clones first so cache misses
    // leave the incoming batch completely untouched.
    let decoded_root = remove_transport_optimized_encodings(root_payload_type, root_batch)
        .map_err(conversion_err)?;

    let decoded_res_attrs = match records.get(ArrowPayloadType::ResourceAttrs) {
        Some(rb) if rb.num_rows() > 0 => Some(
            remove_transport_optimized_encodings(ArrowPayloadType::ResourceAttrs, rb)
                .map_err(conversion_err)?,
        ),
        _ => None,
    };

    let wants_log_file_path = root_payload_type == ArrowPayloadType::Logs
        && association
            .sources
            .contains(&PodAssociationSource::LogFilePath);

    let decoded_log_attrs = if wants_log_file_path {
        match records.get(ArrowPayloadType::LogAttrs) {
            Some(rb) if rb.num_rows() > 0 => Some(
                remove_transport_optimized_encodings(ArrowPayloadType::LogAttrs, rb)
                    .map_err(conversion_err)?,
            ),
            _ => None,
        }
    } else {
        None
    };

    // Extract per-row resource IDs from the root `resource.id` column (if present).
    let orig_res_ids = extract_resource_ids(&decoded_root)?;

    // Build lookup maps for existing resource attributes and log file paths.
    let res_lookup = decoded_res_attrs
        .as_ref()
        .map(|rb| scan_resource_lookup_attrs(rb, &association.file_path_attribute))
        .transpose()?
        .unwrap_or_default();

    let log_paths_by_log_id = decoded_log_attrs
        .as_ref()
        .map(|rb| scan_log_file_paths(rb, &association.file_path_attribute))
        .transpose()?
        .unwrap_or_default();

    let log_ids = if !log_paths_by_log_id.is_empty() {
        extract_root_u16_ids(&decoded_root)?
    } else {
        None
    };

    // Resolve each root row to its associated pod key and check cache hit/miss.
    let mut row_matches: Vec<Option<PodKey>> = Vec::with_capacity(num_rows);
    let mut seen_lookups: HashSet<(Option<u16>, String, String)> = HashSet::new();
    let mut stats = EnrichmentStats::default();
    let mut any_hit = false;

    for (row_idx, &orig_res_id) in orig_res_ids.iter().enumerate() {
        let log_file_path = log_ids
            .as_ref()
            .and_then(|ids| ids[row_idx])
            .and_then(|log_id| log_paths_by_log_id.get(&log_id))
            .map(String::as_str);

        let pod_key = resolve_pod_key(
            association,
            orig_res_id.and_then(|id| res_lookup.get(&id)),
            log_file_path,
        );

        match pod_key {
            Some(key) => {
                let is_hit = snapshot.get(&key.namespace, &key.pod_name).is_some();
                if seen_lookups.insert((orig_res_id, key.namespace.clone(), key.pod_name.clone())) {
                    if is_hit {
                        stats.cache_hits += 1;
                    } else {
                        stats.cache_misses += 1;
                    }
                }
                if is_hit {
                    any_hit = true;
                    row_matches.push(Some(key));
                } else {
                    row_matches.push(None);
                }
            }
            None => row_matches.push(None),
        }
    }

    if !any_hit {
        return Ok(stats);
    }

    // Group rows by `(orig_res_id, matched_pod_key)` to determine whether any `orig_res_id` needs
    // splitting across multiple pods (common for multi-file `filelog` batches).
    let mut max_res_id: Option<u16> = orig_res_ids.iter().flatten().copied().max();
    let mut used_ids: HashSet<u16> = orig_res_ids.iter().flatten().copied().collect();
    if let Some(ref res_attrs) = decoded_res_attrs
        && let Some(parent_ids) = res_attrs
            .column_by_name(consts::PARENT_ID)
            .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
    {
        for i in 0..parent_ids.len() {
            if !parent_ids.is_null(i) {
                let id = parent_ids.value(i);
                max_res_id = Some(max_res_id.map_or(id, |cur| cur.max(id)));
                let _ = used_ids.insert(id);
            }
        }
    }
    let mut next_res_id: u16 = max_res_id.map_or(0, |m| m.wrapping_add(1));

    // Track target resource IDs assigned to each `(orig_res_id, Option<PodKey>)`.
    let mut group_to_target_id: HashMap<(Option<u16>, Option<PodKey>), u16> = HashMap::new();
    let mut orig_id_primary_claimed: HashSet<u16> = HashSet::new();
    let mut orig_to_targets: HashMap<u16, Vec<u16>> = HashMap::new();
    let mut target_enrichment: HashMap<u16, PodKey> = HashMap::new();
    let mut new_res_ids: Vec<Option<u16>> = Vec::with_capacity(num_rows);
    let mut root_res_ids_changed = false;

    for (row_idx, orig_id) in orig_res_ids.iter().copied().enumerate() {
        let matched = row_matches[row_idx].clone();
        // If this row had no resource ID and didn't match any pod, keep it null.
        if orig_id.is_none() && matched.is_none() {
            new_res_ids.push(None);
            continue;
        }

        let group_key = (orig_id, matched.clone());
        let target_id = if let Some(&existing) = group_to_target_id.get(&group_key) {
            existing
        } else {
            let assigned = match orig_id {
                Some(id) if orig_id_primary_claimed.insert(id) => id,
                _ => {
                    root_res_ids_changed = true;
                    allocate_next_u16_id(&mut next_res_id, &mut used_ids)?
                }
            };
            let _ = group_to_target_id.insert(group_key, assigned);
            if let Some(id) = orig_id {
                orig_to_targets.entry(id).or_default().push(assigned);
            }
            if let Some(pod_key) = matched {
                let _ = target_enrichment.insert(assigned, pod_key);
            }
            assigned
        };

        if Some(target_id) != orig_id {
            root_res_ids_changed = true;
        }
        new_res_ids.push(Some(target_id));
    }

    // Update the root batch when we decoded transport encodings or split resource IDs.
    let updated_root = if root_res_ids_changed {
        replace_resource_ids(&decoded_root, &new_res_ids)?
    } else {
        decoded_root
    };
    records
        .set(root_payload_type, updated_root)
        .map_err(conversion_err)?;

    // Build enriched `ResourceAttrs` preserving all existing attributes and upserting `k8s.*`.
    let new_res_attrs = build_enriched_resource_attrs(
        decoded_res_attrs.as_ref(),
        &orig_to_targets,
        &target_enrichment,
        snapshot,
    )?;
    if new_res_attrs.num_rows() > 0 {
        records
            .set(ArrowPayloadType::ResourceAttrs, new_res_attrs)
            .map_err(conversion_err)?;
    }

    Ok(stats)
}

fn allocate_next_u16_id(cursor: &mut u16, used: &mut HashSet<u16>) -> Result<u16, EngineError> {
    if used.len() > usize::from(u16::MAX) {
        return Err(EngineError::PdataConversionError {
            error: "k8sattributes processor exceeded u16::MAX distinct resources in one batch"
                .to_string(),
        });
    }
    loop {
        let candidate = *cursor;
        *cursor = cursor.wrapping_add(1);
        if used.insert(candidate) {
            return Ok(candidate);
        }
    }
}

fn resolve_pod_key(
    association: &PodAssociationConfig,
    res_attrs: Option<&ResourceLookupAttrs>,
    log_file_path: Option<&str>,
) -> Option<PodKey> {
    for source in &association.sources {
        match source {
            PodAssociationSource::ResourceAttributes => {
                if let Some(attrs) = res_attrs
                    && let (Some(ns), Some(pod)) = (&attrs.namespace, &attrs.pod_name)
                {
                    return Some(PodKey {
                        namespace: ns.clone(),
                        pod_name: pod.clone(),
                        container_name: None,
                    });
                }
            }
            PodAssociationSource::LogFilePath => {
                let candidate = log_file_path
                    .or_else(|| res_attrs.and_then(|attrs| attrs.file_path.as_deref()));
                if let Some(path) = candidate
                    && let Some(parsed) = parse_k8s_log_path(path)
                {
                    return Some(PodKey {
                        namespace: parsed.namespace,
                        pod_name: parsed.pod_name,
                        container_name: Some(parsed.container_name),
                    });
                }
            }
        }
    }
    None
}

fn extract_resource_ids(root: &RecordBatch) -> Result<Vec<Option<u16>>, EngineError> {
    let num_rows = root.num_rows();
    let Some(resource_col) = root.column_by_name(consts::RESOURCE) else {
        return Ok(vec![None; num_rows]);
    };
    let resource_struct = resource_col
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "resource column is not a StructArray".to_string(),
        })?;
    let Some(id_col) = resource_struct.column_by_name(consts::ID) else {
        return Ok(vec![None; num_rows]);
    };
    let id_arr = id_col
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "resource.id column is not UInt16".to_string(),
        })?;

    let mut ids = Vec::with_capacity(num_rows);
    for i in 0..num_rows {
        if resource_struct.is_null(i) || id_arr.is_null(i) {
            ids.push(None);
        } else {
            ids.push(Some(id_arr.value(i)));
        }
    }
    Ok(ids)
}

fn extract_root_u16_ids(root: &RecordBatch) -> Result<Option<Vec<Option<u16>>>, EngineError> {
    let Some(id_col) = root.column_by_name(consts::ID) else {
        return Ok(None);
    };
    let id_arr = id_col
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "root id column is not UInt16".to_string(),
        })?;
    let mut ids = Vec::with_capacity(root.num_rows());
    for i in 0..root.num_rows() {
        ids.push((!id_arr.is_null(i)).then(|| id_arr.value(i)));
    }
    Ok(Some(ids))
}

fn replace_resource_ids(
    root: &RecordBatch,
    new_ids: &[Option<u16>],
) -> Result<RecordBatch, EngineError> {
    let id_array: ArrayRef = Arc::new(UInt16Array::from(new_ids.to_vec()));
    let id_field = Arc::new(Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding());

    let schema = root.schema();
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    let mut columns: Vec<ArrayRef> = root.columns().to_vec();

    if let Some(res_idx) = schema
        .fields()
        .iter()
        .position(|f| f.name() == consts::RESOURCE)
    {
        let existing_struct = columns[res_idx]
            .as_any()
            .downcast_ref::<StructArray>()
            .ok_or_else(|| EngineError::PdataConversionError {
                error: "resource column is not a StructArray".to_string(),
            })?;

        let mut child_fields: Vec<Arc<Field>> = existing_struct.fields().iter().cloned().collect();
        let mut child_arrays: Vec<ArrayRef> = existing_struct.columns().to_vec();

        if let Some(id_idx) = child_fields.iter().position(|f| f.name() == consts::ID) {
            child_fields[id_idx] = id_field;
            child_arrays[id_idx] = id_array;
        } else {
            child_fields.insert(0, id_field);
            child_arrays.insert(0, id_array);
        }

        // Preserve existing valid rows and mark newly enriched rows valid; when any previously
        // null struct row becomes valid, null out its sibling child fields so stale values
        // underneath the old struct null bitmap are never exposed.
        let new_nulls = if let Some(existing_nulls) = existing_struct.nulls() {
            let mut any_null = false;
            let mut any_unmasked = false;
            let valid_bits: Vec<bool> = (0..new_ids.len())
                .map(|i| {
                    let was_valid = existing_nulls.is_valid(i);
                    let now_valid = was_valid || new_ids[i].is_some();
                    if !now_valid {
                        any_null = true;
                    }
                    if !was_valid && now_valid {
                        any_unmasked = true;
                    }
                    now_valid
                })
                .collect();

            if any_unmasked {
                for (col_idx, field) in child_fields.iter_mut().enumerate() {
                    if field.name() == consts::ID {
                        continue;
                    }
                    child_arrays[col_idx] =
                        mask_unmasked_child_rows(&child_arrays[col_idx], existing_nulls, new_ids)?;
                    if !field.is_nullable() {
                        *field = Arc::new((**field).clone().with_nullable(true));
                    }
                }
            }

            any_null.then(|| NullBuffer::from(valid_bits))
        } else {
            None
        };

        let new_struct = StructArray::try_new(child_fields.clone().into(), child_arrays, new_nulls)
            .map_err(|e| EngineError::PdataConversionError {
                error: format!("failed to rebuild resource struct: {e}"),
            })?;

        let existing_field = &fields[res_idx];
        fields[res_idx] = Arc::new(
            Field::new(
                existing_field.name(),
                DataType::Struct(child_fields.into()),
                existing_field.is_nullable(),
            )
            .with_metadata(existing_field.metadata().clone()),
        );
        columns[res_idx] = Arc::new(new_struct);
    } else {
        let child_fields: Vec<Arc<Field>> = vec![id_field];
        let new_struct = StructArray::try_new(child_fields.clone().into(), vec![id_array], None)
            .map_err(|e| EngineError::PdataConversionError {
                error: format!("failed to construct resource struct: {e}"),
            })?;
        fields.push(Arc::new(Field::new(
            consts::RESOURCE,
            DataType::Struct(child_fields.into()),
            true,
        )));
        columns.push(Arc::new(new_struct));
    }

    let new_schema = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
    RecordBatch::try_new(new_schema, columns).map_err(|e| EngineError::PdataConversionError {
        error: format!("failed to rebuild root record batch: {e}"),
    })
}

fn mask_unmasked_child_rows(
    arr: &ArrayRef,
    existing_nulls: &NullBuffer,
    new_ids: &[Option<u16>],
) -> Result<ArrayRef, EngineError> {
    let keep_mask = NullBuffer::from_iter(
        (0..arr.len()).map(|i| existing_nulls.is_valid(i) || new_ids[i].is_none()),
    );
    let combined = NullBuffer::union(arr.nulls(), Some(&keep_mask));
    let data = arr
        .to_data()
        .into_builder()
        .nulls(combined)
        .build()
        .map_err(|e| EngineError::PdataConversionError {
            error: format!("failed to mask sibling resource column: {e}"),
        })?;
    Ok(make_array(data))
}

fn scan_resource_lookup_attrs(
    rb: &RecordBatch,
    file_path_attr: &str,
) -> Result<HashMap<u16, ResourceLookupAttrs>, EngineError> {
    let parent_ids = rb
        .column_by_name(consts::PARENT_ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "resource attrs parent_id column missing or not UInt16".to_string(),
        })?;
    let key_col = rb.column_by_name(consts::ATTRIBUTE_KEY).ok_or_else(|| {
        EngineError::PdataConversionError {
            error: "resource attrs key column missing".to_string(),
        }
    })?;
    let key_acc = StringArrayAccessor::try_new(key_col).map_err(conversion_err)?;
    let type_col = rb
        .column_by_name(consts::ATTRIBUTE_TYPE)
        .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "resource attrs type column missing or not UInt8".to_string(),
        })?;
    let Some(str_col) = rb.column_by_name(consts::ATTRIBUTE_STR) else {
        return Ok(HashMap::new());
    };
    let str_acc = StringArrayAccessor::try_new(str_col).map_err(conversion_err)?;

    let mut map: HashMap<u16, ResourceLookupAttrs> = HashMap::new();
    for i in 0..rb.num_rows() {
        if parent_ids.is_null(i) || type_col.is_null(i) {
            continue;
        }
        if type_col.value(i) != AttributeValueType::Str as u8 {
            continue;
        }
        let Some(key) = key_acc.str_at(i) else {
            continue;
        };
        if key != "k8s.namespace.name" && key != "k8s.pod.name" && key != file_path_attr {
            continue;
        }
        let Some(val) = str_acc.str_at(i) else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        let entry = map.entry(parent_ids.value(i)).or_default();
        if key == "k8s.namespace.name" {
            entry.namespace = Some(val.to_string());
        } else if key == "k8s.pod.name" {
            entry.pod_name = Some(val.to_string());
        } else if key == file_path_attr {
            entry.file_path = Some(val.to_string());
        }
    }
    Ok(map)
}

fn scan_log_file_paths(
    rb: &RecordBatch,
    file_path_attr: &str,
) -> Result<HashMap<u16, String>, EngineError> {
    let parent_ids = rb
        .column_by_name(consts::PARENT_ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "log attrs parent_id column missing or not UInt16".to_string(),
        })?;
    let key_col = rb.column_by_name(consts::ATTRIBUTE_KEY).ok_or_else(|| {
        EngineError::PdataConversionError {
            error: "log attrs key column missing".to_string(),
        }
    })?;
    let key_acc = StringArrayAccessor::try_new(key_col).map_err(conversion_err)?;
    let type_col = rb
        .column_by_name(consts::ATTRIBUTE_TYPE)
        .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
        .ok_or_else(|| EngineError::PdataConversionError {
            error: "log attrs type column missing or not UInt8".to_string(),
        })?;
    let Some(str_col) = rb.column_by_name(consts::ATTRIBUTE_STR) else {
        return Ok(HashMap::new());
    };
    let str_acc = StringArrayAccessor::try_new(str_col).map_err(conversion_err)?;

    let mut map: HashMap<u16, String> = HashMap::new();
    for i in 0..rb.num_rows() {
        if parent_ids.is_null(i) || type_col.is_null(i) {
            continue;
        }
        if type_col.value(i) != AttributeValueType::Str as u8 {
            continue;
        }
        if key_acc.str_at(i) != Some(file_path_attr) {
            continue;
        }
        if let Some(val) = str_acc.str_at(i)
            && !val.is_empty()
        {
            let _ = map.insert(parent_ids.value(i), val.to_string());
        }
    }
    Ok(map)
}

fn build_enriched_resource_attrs(
    existing: Option<&RecordBatch>,
    orig_to_targets: &HashMap<u16, Vec<u16>>,
    target_enrichment: &HashMap<u16, PodKey>,
    snapshot: &PodCacheSnapshot,
) -> Result<RecordBatch, EngineError> {
    // Precompute the set of `(target_id, key)` pairs that enrichment will write so existing rows
    // with the same key are replaced (upsert semantics) rather than duplicated.
    let mut enriched_by_target: Vec<(u16, Vec<(String, String)>)> =
        Vec::with_capacity(target_enrichment.len());
    let mut overwrite_keys: HashMap<u16, HashSet<String>> =
        HashMap::with_capacity(target_enrichment.len());

    let mut sorted_targets: Vec<u16> = target_enrichment.keys().copied().collect();
    sorted_targets.sort_unstable();

    for target_id in sorted_targets {
        let pod_key = &target_enrichment[&target_id];
        let Some(cached_attrs) = snapshot.get(&pod_key.namespace, &pod_key.pod_name) else {
            continue;
        };

        let mut attrs = Vec::with_capacity(cached_attrs.len() + 3);
        let mut key_set = HashSet::with_capacity(cached_attrs.len() + 3);
        // Push built-in identity keys first so overlapping `extract.labels.prefix` keys cannot
        // shadow authoritative `k8s.*` attributes or emit duplicate rows.
        let mut push_unique = |k: String, v: String| {
            if key_set.insert(k.clone()) {
                attrs.push((k, v));
            }
        };
        push_unique("k8s.namespace.name".to_string(), pod_key.namespace.clone());
        push_unique("k8s.pod.name".to_string(), pod_key.pod_name.clone());
        if let Some(container) = &pod_key.container_name {
            push_unique("k8s.container.name".to_string(), container.clone());
        }
        for (k, v) in cached_attrs {
            push_unique(k.clone(), v.clone());
        }

        let _ = overwrite_keys.insert(target_id, key_set);
        enriched_by_target.push((target_id, attrs));
    }

    let mut builder = StrKeysAttributesRecordBatchBuilder::<u16>::new();

    // Copy preserved existing attributes (duplicating across split targets when an original
    // resource ID was split into multiple per-pod resource IDs).
    if let Some(rb) = existing {
        let parent_ids = rb
            .column_by_name(consts::PARENT_ID)
            .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
            .ok_or_else(|| EngineError::PdataConversionError {
                error: "resource attrs parent_id column missing or not UInt16".to_string(),
            })?;
        let key_col = rb.column_by_name(consts::ATTRIBUTE_KEY).ok_or_else(|| {
            EngineError::PdataConversionError {
                error: "resource attrs key column missing".to_string(),
            }
        })?;
        let key_acc = StringArrayAccessor::try_new(key_col).map_err(conversion_err)?;
        let type_col = rb
            .column_by_name(consts::ATTRIBUTE_TYPE)
            .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
            .ok_or_else(|| EngineError::PdataConversionError {
                error: "resource attrs type column missing or not UInt8".to_string(),
            })?;

        let str_acc = rb
            .column_by_name(consts::ATTRIBUTE_STR)
            .map(StringArrayAccessor::try_new)
            .transpose()
            .map_err(conversion_err)?;
        let int_acc = rb
            .column_by_name(consts::ATTRIBUTE_INT)
            .map(Int64ArrayAccessor::try_new)
            .transpose()
            .map_err(conversion_err)?;
        let double_acc = rb
            .column_by_name(consts::ATTRIBUTE_DOUBLE)
            .map(MaybeDictArrayAccessor::<Float64Array>::try_new)
            .transpose()
            .map_err(conversion_err)?;
        let bool_col = rb
            .column_by_name(consts::ATTRIBUTE_BOOL)
            .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());
        let bytes_acc = rb
            .column_by_name(consts::ATTRIBUTE_BYTES)
            .map(ByteArrayAccessor::try_new)
            .transpose()
            .map_err(conversion_err)?;
        let ser_acc = rb
            .column_by_name(consts::ATTRIBUTE_SER)
            .map(ByteArrayAccessor::try_new)
            .transpose()
            .map_err(conversion_err)?;

        for i in 0..rb.num_rows() {
            if parent_ids.is_null(i) || type_col.is_null(i) {
                continue;
            }
            let orig_parent_id = parent_ids.value(i);
            let Some(key) = key_acc.str_at(i) else {
                continue;
            };
            let Ok(value_type) = AttributeValueType::try_from(type_col.value(i)) else {
                continue;
            };

            let single_target = [orig_parent_id];
            let targets: &[u16] = orig_to_targets
                .get(&orig_parent_id)
                .map_or(&single_target, Vec::as_slice);

            for &target_id in targets {
                if overwrite_keys
                    .get(&target_id)
                    .is_some_and(|keys| keys.contains(key))
                {
                    continue;
                }
                append_existing_attr_row(
                    &mut builder,
                    target_id,
                    key,
                    value_type,
                    i,
                    str_acc.as_ref(),
                    int_acc.as_ref(),
                    double_acc.as_ref(),
                    bool_col,
                    bytes_acc.as_ref(),
                    ser_acc.as_ref(),
                );
            }
        }
    }

    // Append enriched k8s.* string attributes for each matched target resource ID.
    for (target_id, attrs) in &enriched_by_target {
        for (key, value) in attrs {
            builder.append_parent_id(target_id);
            builder.append_key(key);
            builder.any_values_builder.append_str(value.as_bytes());
        }
    }

    builder
        .finish()
        .map_err(|e| EngineError::PdataConversionError {
            error: format!("failed to build enriched resource attributes batch: {e}"),
        })
}

fn append_existing_attr_row(
    builder: &mut StrKeysAttributesRecordBatchBuilder<u16>,
    parent_id: u16,
    key: &str,
    value_type: AttributeValueType,
    row_idx: usize,
    str_acc: Option<&StringArrayAccessor<'_>>,
    int_acc: Option<&Int64ArrayAccessor<'_>>,
    double_acc: Option<&MaybeDictArrayAccessor<'_, Float64Array>>,
    bool_col: Option<&BooleanArray>,
    bytes_acc: Option<&ByteArrayAccessor<'_>>,
    ser_acc: Option<&ByteArrayAccessor<'_>>,
) {
    // OTAP builders omit typed columns whose values are all defaults ("", 0, 0.0, b"").
    // Match `ResolvedAnyValue::resolve` so missing or null cells preserve the default value
    // (or `Empty` for null bool/slice/map) instead of silently dropping the attribute.
    builder.append_parent_id(&parent_id);
    builder.append_key(key);
    match value_type {
        AttributeValueType::Str => {
            let val = str_acc.and_then(|c| c.str_at(row_idx)).unwrap_or_default();
            builder.any_values_builder.append_str(val.as_bytes());
        }
        AttributeValueType::Int => {
            let val = int_acc
                .and_then(|c| c.value_at(row_idx))
                .unwrap_or_default();
            builder.any_values_builder.append_int(val);
        }
        AttributeValueType::Double => {
            let val = double_acc
                .and_then(|c| c.value_at(row_idx))
                .unwrap_or_default();
            builder.any_values_builder.append_double(val);
        }
        AttributeValueType::Bool => {
            if let Some(val) =
                bool_col.and_then(|c| (!c.is_null(row_idx)).then(|| c.value(row_idx)))
            {
                builder.any_values_builder.append_bool(val);
            } else {
                builder.any_values_builder.append_empty();
            }
        }
        AttributeValueType::Bytes => {
            let val = bytes_acc
                .and_then(|c| c.slice_at(row_idx))
                .unwrap_or_default();
            builder.any_values_builder.append_bytes(val);
        }
        AttributeValueType::Slice => {
            if let Some(val) = ser_acc.and_then(|c| c.slice_at(row_idx)) {
                builder.any_values_builder.append_slice(val);
            } else {
                builder.any_values_builder.append_empty();
            }
        }
        AttributeValueType::Map => {
            if let Some(val) = ser_acc.and_then(|c| c.slice_at(row_idx)) {
                builder.any_values_builder.append_map(val);
            } else {
                builder.any_values_builder.append_empty();
            }
        }
        AttributeValueType::Empty => {
            builder.any_values_builder.append_empty();
        }
    }
}

fn conversion_err(err: impl std::fmt::Display) -> EngineError {
    EngineError::PdataConversionError {
        error: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{DictionaryArray, Int64Array, StringArray, UInt32Array};
    use arrow::datatypes::{UInt8Type, UInt16Type};
    use bytes::BytesMut;
    use otel_arrow_dfe_pdata::TryIntoWithOptions;
    use otel_arrow_dfe_pdata::otap::Logs;
    use otel_arrow_dfe_pdata::otap::transform::transport_optimize::apply_transport_optimized_encodings;
    use otel_arrow_dfe_pdata::otlp::OtlpProtoBytes;
    use otel_arrow_dfe_pdata::proto::opentelemetry::{
        collector::{
            logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
            trace::v1::ExportTraceServiceRequest,
        },
        common::v1::{AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber},
        metrics::v1::{Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics},
        resource::v1::Resource,
        trace::v1::{ResourceSpans, ScopeSpans, Span},
    };
    use otel_arrow_dfe_pdata_codec::OtapPayload;
    use prost::Message as ProstMessage;

    fn logs_to_otap(req: &ExportLogsServiceRequest) -> OtapArrowRecords {
        let mut bytes = BytesMut::new();
        req.encode(&mut bytes).expect("encode logs");
        let payload: OtapPayload = OtlpProtoBytes::ExportLogsRequest(bytes.freeze()).into();
        payload.try_into_with_default().expect("logs to otap")
    }

    fn otap_to_logs(records: OtapArrowRecords) -> ExportLogsServiceRequest {
        let otlp: OtlpProtoBytes = OtapPayload::from_otap(records)
            .try_into_with_default()
            .expect("otap to logs");
        let OtlpProtoBytes::ExportLogsRequest(bytes) = otlp else {
            panic!("expected ExportLogsRequest");
        };
        ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode logs")
    }

    fn metrics_to_otap(req: &ExportMetricsServiceRequest) -> OtapArrowRecords {
        let mut bytes = BytesMut::new();
        req.encode(&mut bytes).expect("encode metrics");
        let payload: OtapPayload = OtlpProtoBytes::ExportMetricsRequest(bytes.freeze()).into();
        payload.try_into_with_default().expect("metrics to otap")
    }

    fn otap_to_metrics(records: OtapArrowRecords) -> ExportMetricsServiceRequest {
        let otlp: OtlpProtoBytes = OtapPayload::from_otap(records)
            .try_into_with_default()
            .expect("otap to metrics");
        let OtlpProtoBytes::ExportMetricsRequest(bytes) = otlp else {
            panic!("expected ExportMetricsRequest");
        };
        ExportMetricsServiceRequest::decode(bytes.as_ref()).expect("decode metrics")
    }

    fn traces_to_otap(req: &ExportTraceServiceRequest) -> OtapArrowRecords {
        let mut bytes = BytesMut::new();
        req.encode(&mut bytes).expect("encode traces");
        let payload: OtapPayload = OtlpProtoBytes::ExportTracesRequest(bytes.freeze()).into();
        payload.try_into_with_default().expect("traces to otap")
    }

    fn otap_to_traces(records: OtapArrowRecords) -> ExportTraceServiceRequest {
        let otlp: OtlpProtoBytes = OtapPayload::from_otap(records)
            .try_into_with_default()
            .expect("otap to traces");
        let OtlpProtoBytes::ExportTracesRequest(bytes) = otlp else {
            panic!("expected ExportTracesRequest");
        };
        ExportTraceServiceRequest::decode(bytes.as_ref()).expect("decode traces")
    }

    fn unique_attrs(resource: Option<&Resource>) -> HashMap<String, AnyValue> {
        let mut map = HashMap::new();
        if let Some(res) = resource {
            for kv in &res.attributes {
                let val = kv.value.clone().unwrap_or_default();
                let prev = map.insert(kv.key.clone(), val);
                assert!(
                    prev.is_none(),
                    "duplicate resource attribute key: {}",
                    kv.key
                );
            }
        }
        map
    }

    /// Scenario: Enriching an `OtapArrowRecords` batch with no root batch or zero rows.
    /// Guarantees: Enrichment succeeds as a no-op with zero hits and zero misses.
    #[test]
    fn test_enrich_empty_batch_is_noop() {
        let mut records = OtapArrowRecords::Logs(Logs::default());
        let snapshot = PodCacheSnapshot::default();
        let stats = enrich_otap_batch(&mut records, &snapshot, &PodAssociationConfig::default())
            .expect("empty batch should succeed");
        assert_eq!(stats, EnrichmentStats::default());
    }

    /// Scenario: Enriching Metrics and Traces batches via `k8s.namespace.name` and `k8s.pod.name`.
    /// Guarantees: Resource attributes are enriched and child payloads (`NumberDataPoints`,
    /// `Span` fields, and scope attributes) survive intact through OTLP round-trip.
    #[test]
    fn test_enrich_metrics_and_traces_preserve_child_payloads() {
        let snapshot = PodCacheSnapshot::from_entries(vec![(
            "prod",
            "api-0",
            vec![
                ("k8s.pod.uid", "uid-api-0"),
                ("k8s.node.name", "node-a"),
                ("k8s.statefulset.name", "api"),
            ],
        )]);
        let assoc = PodAssociationConfig::default();

        // Metrics batch.
        let metrics_req = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics::new(
                Resource {
                    attributes: vec![
                        KeyValue::new("k8s.namespace.name", AnyValue::new_string("prod")),
                        KeyValue::new("k8s.pod.name", AnyValue::new_string("api-0")),
                    ],
                    ..Default::default()
                },
                vec![ScopeMetrics::new(
                    InstrumentationScope::build().name("meter").finish(),
                    vec![
                        Metric::build()
                            .name("requests_total")
                            .data_gauge(Gauge::new(vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(100u64)
                                    .value_double(42.5)
                                    .finish(),
                            ]))
                            .finish(),
                    ],
                )],
            )],
        };
        let mut metrics_otap = metrics_to_otap(&metrics_req);
        let m_stats = enrich_otap_batch(&mut metrics_otap, &snapshot, &assoc).expect("metrics");
        assert_eq!(
            m_stats,
            EnrichmentStats {
                cache_hits: 1,
                cache_misses: 0
            }
        );
        let m_out = otap_to_metrics(metrics_otap);
        let m_attrs = unique_attrs(m_out.resource_metrics[0].resource.as_ref());
        assert_eq!(
            m_attrs.get("k8s.pod.uid"),
            Some(&AnyValue::new_string("uid-api-0"))
        );
        assert_eq!(
            m_attrs.get("k8s.statefulset.name"),
            Some(&AnyValue::new_string("api"))
        );
        assert_eq!(
            m_out.resource_metrics[0].scope_metrics[0].metrics[0].name,
            "requests_total"
        );

        // Traces batch.
        let traces_req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans::new(
                Resource {
                    attributes: vec![
                        KeyValue::new("k8s.namespace.name", AnyValue::new_string("prod")),
                        KeyValue::new("k8s.pod.name", AnyValue::new_string("api-0")),
                    ],
                    ..Default::default()
                },
                vec![ScopeSpans::new(
                    InstrumentationScope::build().name("tracer").finish(),
                    vec![
                        Span::build()
                            .trace_id(vec![1u8; 16])
                            .span_id(vec![2u8; 8])
                            .name("GET /health")
                            .start_time_unix_nano(10u64)
                            .end_time_unix_nano(20u64)
                            .finish(),
                    ],
                )],
            )],
        };
        let mut traces_otap = traces_to_otap(&traces_req);
        let t_stats = enrich_otap_batch(&mut traces_otap, &snapshot, &assoc).expect("traces");
        assert_eq!(
            t_stats,
            EnrichmentStats {
                cache_hits: 1,
                cache_misses: 0
            }
        );
        let t_out = otap_to_traces(traces_otap);
        let t_attrs = unique_attrs(t_out.resource_spans[0].resource.as_ref());
        assert_eq!(
            t_attrs.get("k8s.pod.uid"),
            Some(&AnyValue::new_string("uid-api-0"))
        );
        assert_eq!(
            t_attrs.get("k8s.node.name"),
            Some(&AnyValue::new_string("node-a"))
        );
        assert_eq!(
            t_out.resource_spans[0].scope_spans[0].spans[0].name,
            "GET /health"
        );
    }

    /// Scenario: Enriching transport-optimized (delta/quasi-delta encoded) OTAP log batches on both
    /// cache hit and cache miss.
    /// Guarantees: Cache hits decode transport encodings and enrich cleanly, while cache misses
    /// leave the incoming transport-encoded batch completely untouched.
    #[test]
    fn test_enrich_transport_optimized_batches_hit_and_miss() {
        let req = ExportLogsServiceRequest::new(vec![
            ResourceLogs::new(
                Resource {
                    attributes: vec![
                        KeyValue::new("k8s.namespace.name", AnyValue::new_string("ns")),
                        KeyValue::new("k8s.pod.name", AnyValue::new_string("pod-1")),
                    ],
                    ..Default::default()
                },
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![
                        LogRecord::build()
                            .time_unix_nano(1u64)
                            .severity_number(SeverityNumber::Info)
                            .body(AnyValue::new_string("msg1"))
                            .finish(),
                    ],
                )],
            ),
            ResourceLogs::new(
                Resource {
                    attributes: vec![
                        KeyValue::new("k8s.namespace.name", AnyValue::new_string("ns")),
                        KeyValue::new("k8s.pod.name", AnyValue::new_string("pod-2")),
                    ],
                    ..Default::default()
                },
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![
                        LogRecord::build()
                            .time_unix_nano(2u64)
                            .severity_number(SeverityNumber::Info)
                            .body(AnyValue::new_string("msg2"))
                            .finish(),
                    ],
                )],
            ),
        ]);

        let mut encoded = logs_to_otap(&req);
        for payload_type in [ArrowPayloadType::Logs, ArrowPayloadType::ResourceAttrs] {
            if let Some(rb) = encoded.get(payload_type).cloned() {
                let (opt, _) = apply_transport_optimized_encodings(&payload_type, &rb)
                    .expect("apply transport optimization");
                encoded.set(payload_type, opt).expect("set opt batch");
            }
        }

        // Cache miss leaves the batch untouched.
        let mut miss_batch = encoded.clone();
        let miss_stats = enrich_otap_batch(
            &mut miss_batch,
            &PodCacheSnapshot::default(),
            &PodAssociationConfig::default(),
        )
        .expect("miss succeeds");
        assert_eq!(
            miss_stats,
            EnrichmentStats {
                cache_hits: 0,
                cache_misses: 2
            }
        );
        assert_eq!(miss_batch, encoded);

        // Cache hit enriches pod-1 while preserving pod-2.
        let snapshot =
            PodCacheSnapshot::from_entries(vec![("ns", "pod-1", vec![("k8s.pod.uid", "uid-1")])]);
        let hit_stats =
            enrich_otap_batch(&mut encoded, &snapshot, &PodAssociationConfig::default())
                .expect("hit succeeds");
        assert_eq!(
            hit_stats,
            EnrichmentStats {
                cache_hits: 1,
                cache_misses: 1
            }
        );
        let out = otap_to_logs(encoded);
        assert_eq!(out.resource_logs.len(), 2);
        let pod1 = out
            .resource_logs
            .iter()
            .find(|rl| {
                unique_attrs(rl.resource.as_ref()).get("k8s.pod.name")
                    == Some(&AnyValue::new_string("pod-1"))
            })
            .expect("pod-1 resource");
        assert_eq!(
            unique_attrs(pod1.resource.as_ref()).get("k8s.pod.uid"),
            Some(&AnyValue::new_string("uid-1"))
        );
    }

    /// Scenario: Enriching a batch whose existing resource attributes contain OTAP default values
    /// (`""`, `0`, `0.0`, `b""`) alongside non-default `Double`, `Bool`, `Bytes`, `Slice`, `Map`,
    /// and `Empty` attributes.
    /// Guarantees: Every existing attribute type and default value is preserved without silent drop.
    #[test]
    fn test_enrich_preserves_otap_default_valued_and_all_typed_attributes() {
        let req = ExportLogsServiceRequest::new(vec![ResourceLogs::new(
            Resource {
                attributes: vec![
                    KeyValue::new("k8s.namespace.name", AnyValue::new_string("default")),
                    KeyValue::new("k8s.pod.name", AnyValue::new_string("worker-0")),
                    KeyValue::new("default.str", AnyValue::new_string("")),
                    KeyValue::new("default.int", AnyValue::new_int(0)),
                    KeyValue::new("default.double", AnyValue::new_double(0.0)),
                    KeyValue::new("default.bytes", AnyValue::new_bytes(Vec::new())),
                    KeyValue::new("nondefault.double", AnyValue::new_double(3.25)),
                    KeyValue::new("nondefault.bool", AnyValue::new_bool(false)),
                    KeyValue::new("nondefault.bytes", AnyValue::new_bytes(vec![0xde, 0xad])),
                    KeyValue::new(
                        "nondefault.slice",
                        AnyValue::new_array(ArrayValue::new(vec![AnyValue::new_string("a")])),
                    ),
                    KeyValue::new(
                        "nondefault.map",
                        AnyValue::new_kvlist(KeyValueList::new(vec![KeyValue::new(
                            "nested",
                            AnyValue::new_int(7),
                        )])),
                    ),
                    KeyValue {
                        key: "explicit.empty".to_string(),
                        value: None,
                    },
                ],
                ..Default::default()
            },
            vec![ScopeLogs::new(
                InstrumentationScope::default(),
                vec![
                    LogRecord::build()
                        .time_unix_nano(1u64)
                        .severity_number(SeverityNumber::Info)
                        .body(AnyValue::new_string("hello"))
                        .finish(),
                ],
            )],
        )]);

        let mut records = logs_to_otap(&req);
        let snapshot = PodCacheSnapshot::from_entries(vec![(
            "default",
            "worker-0",
            vec![("k8s.pod.uid", "uid-worker-0")],
        )]);
        let stats = enrich_otap_batch(&mut records, &snapshot, &PodAssociationConfig::default())
            .expect("enrichment succeeds");
        assert_eq!(stats.cache_hits, 1);

        let out = otap_to_logs(records);
        let attrs = unique_attrs(out.resource_logs[0].resource.as_ref());
        assert_eq!(
            attrs.get("k8s.pod.uid"),
            Some(&AnyValue::new_string("uid-worker-0"))
        );
        assert_eq!(attrs.get("default.str"), Some(&AnyValue::new_string("")));
        assert_eq!(attrs.get("default.int"), Some(&AnyValue::new_int(0)));
        assert_eq!(
            attrs.get("default.double"),
            Some(&AnyValue::new_double(0.0))
        );
        assert_eq!(
            attrs.get("default.bytes"),
            Some(&AnyValue::new_bytes(Vec::new()))
        );
        assert_eq!(
            attrs.get("nondefault.double"),
            Some(&AnyValue::new_double(3.25))
        );
        assert_eq!(
            attrs.get("nondefault.bool"),
            Some(&AnyValue::new_bool(false))
        );
        assert_eq!(
            attrs.get("nondefault.bytes"),
            Some(&AnyValue::new_bytes(vec![0xde, 0xad]))
        );
        assert!(attrs.contains_key("nondefault.slice"));
        assert!(attrs.contains_key("nondefault.map"));
        assert!(attrs.contains_key("explicit.empty"));
    }

    /// Scenario: Enriching a batch whose `resource` `StructArray` has null rows (with non-null
    /// stale sibling values underneath) where only row 0 matches a pod and row 1 stays unmatched,
    /// plus a batch missing the `resource` column entirely.
    /// Guarantees: Row 0 becomes valid in the rebuilt `StructArray` with its stale sibling column
    /// masked to null, row 1 stays null, and missing `resource` columns gain a new struct.
    #[test]
    fn test_enrich_partial_null_resource_struct_sibling_masking_and_missing_resource_col() {
        let id_field =
            Arc::new(Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding());
        let schema_url_field = Arc::new(Field::new(consts::SCHEMA_URL, DataType::Utf8, false));
        let dropped_field = Arc::new(Field::new(
            consts::DROPPED_ATTRIBUTES_COUNT,
            DataType::UInt32,
            false,
        ));

        // Both rows have struct-level NULL, masking stale values in `schema_url` and `dropped`.
        let res_struct = StructArray::try_new(
            vec![id_field, schema_url_field, dropped_field].into(),
            vec![
                Arc::new(UInt16Array::from(vec![None, None])) as ArrayRef,
                Arc::new(StringArray::from(vec!["stale-url-0", "stale-url-1"])) as ArrayRef,
                Arc::new(UInt32Array::from(vec![99u32, 88u32])) as ArrayRef,
            ],
            Some(NullBuffer::from(vec![false, false])),
        )
        .expect("build null resource struct");

        let root_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
            Field::new(consts::RESOURCE, res_struct.data_type().clone(), true),
        ]));
        let root_rb = RecordBatch::try_new(
            root_schema,
            vec![
                Arc::new(UInt16Array::from(vec![Some(0u16), Some(1u16)])) as ArrayRef,
                Arc::new(res_struct) as ArrayRef,
            ],
        )
        .expect("root batch");

        let mut log_attrs_builder = StrKeysAttributesRecordBatchBuilder::<u16>::new();
        log_attrs_builder.append_parent_id(&0);
        log_attrs_builder.append_key("log.file.path");
        log_attrs_builder
            .any_values_builder
            .append_str(b"/var/log/pods/ns_pod-a_uid/app/0.log");
        let log_attrs_rb = log_attrs_builder.finish().expect("log attrs");

        let mut records = OtapArrowRecords::Logs(Logs::default());
        records
            .set(ArrowPayloadType::Logs, root_rb)
            .expect("set logs");
        records
            .set(ArrowPayloadType::LogAttrs, log_attrs_rb.clone())
            .expect("set log attrs");

        let snapshot =
            PodCacheSnapshot::from_entries(vec![("ns", "pod-a", vec![("k8s.pod.uid", "uid-a")])]);
        let stats = enrich_otap_batch(&mut records, &snapshot, &PodAssociationConfig::default())
            .expect("enrich partial null");
        assert_eq!(
            stats,
            EnrichmentStats {
                cache_hits: 1,
                cache_misses: 0
            }
        );

        let updated = records.get(ArrowPayloadType::Logs).expect("updated logs");
        let updated_struct = updated
            .column_by_name(consts::RESOURCE)
            .expect("resource col")
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("StructArray");
        assert!(updated_struct.is_valid(0), "matched row 0 must be non-null");
        assert!(updated_struct.is_null(1), "unmatched row 1 must stay null");

        let url_col = updated_struct
            .column_by_name(consts::SCHEMA_URL)
            .expect("schema_url")
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        assert!(
            url_col.is_null(0),
            "stale schema_url on unmasked row 0 must be nulled"
        );
        let dropped_col = updated_struct
            .column_by_name(consts::DROPPED_ATTRIBUTES_COUNT)
            .expect("dropped")
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("UInt32Array");
        assert!(
            dropped_col.is_null(0),
            "stale dropped count on unmasked row 0 must be nulled"
        );

        // Root batch missing the `resource` column completely should gain a new `resource` struct.
        let no_res_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
        ]));
        let no_res_root = RecordBatch::try_new(
            no_res_schema,
            vec![Arc::new(UInt16Array::from(vec![Some(0u16)])) as ArrayRef],
        )
        .expect("root without resource");
        let mut no_res_records = OtapArrowRecords::Logs(Logs::default());
        no_res_records
            .set(ArrowPayloadType::Logs, no_res_root)
            .expect("set root");
        no_res_records
            .set(ArrowPayloadType::LogAttrs, log_attrs_rb)
            .expect("set log attrs");
        let stats2 = enrich_otap_batch(
            &mut no_res_records,
            &snapshot,
            &PodAssociationConfig::default(),
        )
        .expect("enrich without resource col");
        assert_eq!(stats2.cache_hits, 1);
        let root2 = no_res_records.get(ArrowPayloadType::Logs).expect("root2");
        assert!(root2.column_by_name(consts::RESOURCE).is_some());
    }

    /// Scenario: Allocating a new `u16` resource ID when `u16::MAX` is already used vs when all
    /// 65,536 IDs are occupied.
    /// Guarantees: Sparse batches containing `u16::MAX` wrap around to unused lower IDs instead of
    /// failing prematurely, and genuine exhaustion returns `EngineError::PdataConversionError`.
    #[test]
    fn test_allocate_u16_wraps_around_u16_max_and_errors_when_exhausted() {
        let mut used: HashSet<u16> = HashSet::from([u16::MAX]);
        let mut cursor: u16 = u16::MAX.wrapping_add(1);
        let allocated = allocate_next_u16_id(&mut cursor, &mut used).expect("wraps to 0");
        assert_eq!(allocated, 0);

        let mut full: HashSet<u16> = (0..=u16::MAX).collect();
        let mut full_cursor = 0u16;
        assert!(allocate_next_u16_id(&mut full_cursor, &mut full).is_err());
    }

    /// Scenario: Enriching records with stale `k8s.*` attributes, colliding label keys, custom
    /// `PodAssociationSource` ordering, resource `file_path_attribute` fallback, and multiple
    /// containers from the same pod.
    /// Guarantees: Stale `k8s.*` values are overwritten without duplicates, built-in `k8s.*` keys
    /// win over colliding cached entries, association ordering and fallbacks work as configured,
    /// and multi-container same-pod logs split `resource.id` while counting a single pod hit.
    #[test]
    fn test_enrich_upsert_prefix_collision_association_order_and_stats_dedup() {
        let snapshot = PodCacheSnapshot::from_entries(vec![
            (
                "ns-a",
                "pod-a",
                vec![
                    ("k8s.pod.uid", "fresh-uid-a"),
                    // Simulate a colliding key that matches a built-in identity attribute.
                    ("k8s.pod.name", "spoofed-pod-name"),
                ],
            ),
            ("ns-b", "pod-b", vec![("k8s.pod.uid", "fresh-uid-b")]),
        ]);

        // 1. Stale `k8s.pod.uid` is overwritten without duplicates and `k8s.pod.name` stays intact.
        //    When `ResourceAttributes` is listed first, it wins over `LogFilePath`.
        let req = ExportLogsServiceRequest::new(vec![ResourceLogs::new(
            Resource {
                attributes: vec![
                    KeyValue::new("k8s.namespace.name", AnyValue::new_string("ns-a")),
                    KeyValue::new("k8s.pod.name", AnyValue::new_string("pod-a")),
                    KeyValue::new("k8s.pod.uid", AnyValue::new_string("stale-uid")),
                    KeyValue::new(
                        "custom.path",
                        AnyValue::new_string("/var/log/pods/ns-b_pod-b_uid/sidecar/0.log"),
                    ),
                ],
                ..Default::default()
            },
            vec![ScopeLogs::new(
                InstrumentationScope::default(),
                vec![
                    LogRecord::build()
                        .time_unix_nano(1u64)
                        .severity_number(SeverityNumber::Info)
                        .body(AnyValue::new_string("log1"))
                        .finish(),
                ],
            )],
        )]);

        let mut records_res_first = logs_to_otap(&req);
        let assoc_res_first = PodAssociationConfig {
            sources: vec![
                PodAssociationSource::ResourceAttributes,
                PodAssociationSource::LogFilePath,
            ],
            file_path_attribute: "custom.path".to_string(),
        };
        let _ = enrich_otap_batch(&mut records_res_first, &snapshot, &assoc_res_first)
            .expect("res first");
        let attrs_a = unique_attrs(
            otap_to_logs(records_res_first).resource_logs[0]
                .resource
                .as_ref(),
        );
        assert_eq!(
            attrs_a.get("k8s.pod.uid"),
            Some(&AnyValue::new_string("fresh-uid-a"))
        );
        assert_eq!(
            attrs_a.get("k8s.pod.name"),
            Some(&AnyValue::new_string("pod-a"))
        );

        // 2. Reversing to `LogFilePath` first resolves `pod-b` from resource `custom.path`.
        let mut records_path_first = logs_to_otap(&req);
        let assoc_path_first = PodAssociationConfig {
            sources: vec![PodAssociationSource::LogFilePath],
            file_path_attribute: "custom.path".to_string(),
        };
        let _ = enrich_otap_batch(&mut records_path_first, &snapshot, &assoc_path_first)
            .expect("path first");
        let attrs_b = unique_attrs(
            otap_to_logs(records_path_first).resource_logs[0]
                .resource
                .as_ref(),
        );
        assert_eq!(
            attrs_b.get("k8s.pod.name"),
            Some(&AnyValue::new_string("pod-b"))
        );
        assert_eq!(
            attrs_b.get("k8s.container.name"),
            Some(&AnyValue::new_string("sidecar"))
        );
        assert_eq!(
            attrs_b.get("k8s.pod.uid"),
            Some(&AnyValue::new_string("fresh-uid-b"))
        );

        // 3. Two containers in the same pod split resource.id while deduplicating pod hit count.
        let multi_container = ExportLogsServiceRequest::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![ScopeLogs::new(
                InstrumentationScope::default(),
                vec![
                    LogRecord::build()
                        .time_unix_nano(1u64)
                        .severity_number(SeverityNumber::Info)
                        .body(AnyValue::new_string("c1"))
                        .attributes(vec![KeyValue::new(
                            "log.file.path",
                            AnyValue::new_string("/var/log/pods/ns-a_pod-a_uid/app/0.log"),
                        )])
                        .finish(),
                    LogRecord::build()
                        .time_unix_nano(2u64)
                        .severity_number(SeverityNumber::Info)
                        .body(AnyValue::new_string("c2"))
                        .attributes(vec![KeyValue::new(
                            "log.file.path",
                            AnyValue::new_string("/var/log/pods/ns-a_pod-a_uid/envoy/0.log"),
                        )])
                        .finish(),
                ],
            )],
        )]);
        let mut mc_records = logs_to_otap(&multi_container);
        let mc_stats =
            enrich_otap_batch(&mut mc_records, &snapshot, &PodAssociationConfig::default())
                .expect("multi-container");
        assert_eq!(
            mc_stats,
            EnrichmentStats {
                cache_hits: 1,
                cache_misses: 0
            }
        );
        let mc_out = otap_to_logs(mc_records);
        assert_eq!(mc_out.resource_logs.len(), 2);
    }

    /// Scenario: Preserving resource attributes encoded as `DictionaryArray<UInt8Type>` and
    /// `DictionaryArray<UInt16Type>` columns.
    /// Guarantees: Both dictionary key widths decode cleanly and retain all attribute values.
    #[test]
    fn test_enrich_dictionary_encoded_u8_and_u16_attribute_columns() {
        let keys_u8: DictionaryArray<UInt8Type> =
            vec!["k8s.namespace.name", "k8s.pod.name", "extra.int"]
                .into_iter()
                .collect();
        let strs_u16: DictionaryArray<UInt16Type> =
            vec![Some("ns"), Some("pod-d"), None].into_iter().collect();
        let ints_dict = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![None, None, Some(0u16)]),
            Arc::new(Int64Array::from(vec![77i64])),
        )
        .expect("int dict");

        let res_attrs_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_KEY, keys_u8.data_type().clone(), false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, strs_u16.data_type().clone(), true),
            Field::new(consts::ATTRIBUTE_INT, ints_dict.data_type().clone(), true),
        ]));
        let res_attrs_rb = RecordBatch::try_new(
            res_attrs_schema,
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 0, 0])) as ArrayRef,
                Arc::new(keys_u8) as ArrayRef,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Int as u8,
                ])) as ArrayRef,
                Arc::new(strs_u16) as ArrayRef,
                Arc::new(ints_dict) as ArrayRef,
            ],
        )
        .expect("dict resource attrs");

        let id_field =
            Arc::new(Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding());
        let res_struct = StructArray::try_new(
            vec![id_field].into(),
            vec![Arc::new(UInt16Array::from(vec![Some(0u16)])) as ArrayRef],
            None,
        )
        .expect("resource struct");
        let root_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::RESOURCE,
                res_struct.data_type().clone(),
                true,
            )])),
            vec![Arc::new(res_struct) as ArrayRef],
        )
        .expect("root rb");

        let mut records = OtapArrowRecords::Logs(Logs::default());
        records
            .set(ArrowPayloadType::Logs, root_rb)
            .expect("set root");
        records
            .set(ArrowPayloadType::ResourceAttrs, res_attrs_rb)
            .expect("set attrs");

        let snapshot =
            PodCacheSnapshot::from_entries(vec![("ns", "pod-d", vec![("k8s.pod.uid", "uid-d")])]);
        let stats = enrich_otap_batch(&mut records, &snapshot, &PodAssociationConfig::default())
            .expect("dict enrichment succeeds");
        assert_eq!(
            stats,
            EnrichmentStats {
                cache_hits: 1,
                cache_misses: 0
            }
        );

        let out = otap_to_logs(records);
        let attrs = unique_attrs(out.resource_logs[0].resource.as_ref());
        assert_eq!(
            attrs.get("k8s.pod.uid"),
            Some(&AnyValue::new_string("uid-d"))
        );
        assert_eq!(attrs.get("extra.int"), Some(&AnyValue::new_int(77)));
    }
}
