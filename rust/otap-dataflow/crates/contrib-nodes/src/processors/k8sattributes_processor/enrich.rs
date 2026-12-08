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

        let new_struct =
            StructArray::try_new(child_fields.clone().into(), child_arrays, new_nulls).map_err(
                |e| EngineError::PdataConversionError {
                    error: format!("failed to rebuild resource struct: {e}"),
                },
            )?;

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
            let val = int_acc.and_then(|c| c.value_at(row_idx)).unwrap_or_default();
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
