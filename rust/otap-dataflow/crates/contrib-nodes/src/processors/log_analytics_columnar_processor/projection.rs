// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use arrow::array::{
    ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use otel_arrow_dfe_pdata_views::views::{
    common::{AnyValueView, AttributeView, InstrumentationScopeView, ValueType},
    logs::{LogRecordView, LogsDataView, ResourceLogsView, ScopeLogsView},
    resource::ResourceView,
};
use std::{collections::BTreeMap, sync::Arc};

const TIME: &str = "TimeGenerated";
const MAX_COLUMNS: usize = 128;
const MAX_NAME_BYTES: usize = 256;
// Bound temporary projection independently of the size of the compressed output.
pub(super) const MAX_INPUT_BYTES: usize = 8 << 20;
pub(super) const MAX_INPUT_ROWS: usize = 8192;

/// Log Analytics reserved column names, compared case-insensitively.
const RESERVED: &[&str] = &[
    "id",
    "billedsize",
    "isbillable",
    "invalidtimegenerated",
    "tenantid",
    "title",
    "type",
    "uniqueid",
    "kind",
    "time",
    "partition",
];

/// Columns the processor fills from the log record itself.
const INTRINSIC: &[&str] = &[TIME, "Body", "SeverityText", "SeverityNumber"];

/// Map an attribute key to a valid Log Analytics column name (LCP demo renaming rules).
///
/// Characters other than ASCII letters, digits and `_` become `_` (`Tenant.id` -> `Tenant_id`). A name that would
/// still be unusable (reserved by Log Analytics, starting with `_`, or matching a column the processor fills from the
/// record) is wrapped as `geneva__<name>__` (`TenantId` -> `geneva__TenantId__`), so the original name can be
/// recovered by stripping the prefix and suffix.
fn column_name(attribute: &str) -> String {
    let name: String = attribute
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    let unusable = name.starts_with('_')
        || RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&name))
        || INTRINSIC.iter().any(|i| i.eq_ignore_ascii_case(&name));
    if unusable {
        format!("geneva__{name}__")
    } else {
        name
    }
}

fn folded_column_name(column: &str) -> String {
    column.to_ascii_lowercase()
}

/// Serialize a non-scalar value as JSON text (Log Analytics `dynamic` columns are JSON strings).
fn json_value<'a, V: AnyValueView<'a>>(value: &V) -> Result<serde_json::Value, &'static str> {
    Ok(match value.value_type() {
        ValueType::Empty => serde_json::Value::Null,
        ValueType::String => serde_json::Value::String(
            std::str::from_utf8(value.as_string().ok_or("invalid string")?)
                .map_err(|_| "invalid UTF-8 string")?
                .into(),
        ),
        ValueType::Bool => value.as_bool().ok_or("invalid boolean")?.into(),
        ValueType::Int64 => value.as_int64().ok_or("invalid integer")?.into(),
        ValueType::Double => value.as_double().ok_or("invalid double")?.into(),
        ValueType::Bytes => serde_json::Value::String(
            value
                .as_bytes()
                .ok_or("invalid bytes")?
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        ),
        ValueType::Array => serde_json::Value::Array(
            value
                .as_array()
                .ok_or("invalid array")?
                .map(|item| json_value(&item))
                .collect::<Result<_, _>>()?,
        ),
        ValueType::KeyValueList => {
            let mut map = serde_json::Map::new();
            for kv in value.as_kvlist().ok_or("invalid map")? {
                let key = std::str::from_utf8(kv.key()).map_err(|_| "invalid map key")?;
                let item = match kv.value() {
                    Some(item) => json_value(&item)?,
                    None => serde_json::Value::Null,
                };
                _ = map.insert(key.into(), item);
            }
            serde_json::Value::Object(map)
        }
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    String,
    Long,
    Real,
    Boolean,
}

enum Cell {
    Null,
    String(String),
    Long(i64),
    Real(f64),
    Boolean(bool),
}

impl Cell {
    fn text(bytes: &[u8], budget: usize) -> Result<Self, &'static str> {
        if bytes.len() > budget {
            return Err("projected input exceeds memory budget");
        }
        Ok(Self::String(
            std::str::from_utf8(bytes)
                .map_err(|_| "invalid UTF-8 string")?
                .into(),
        ))
    }

    fn from_value<'a>(
        value: Option<&impl AnyValueView<'a>>,
        budget: usize,
    ) -> Result<Self, &'static str> {
        let Some(v) = value else {
            return Ok(Self::Null);
        };
        Ok(match v.value_type() {
            ValueType::Empty => Self::Null,
            ValueType::String => Self::text(v.as_string().ok_or("invalid string")?, budget)?,
            ValueType::Bool => Self::Boolean(v.as_bool().ok_or("invalid boolean")?),
            ValueType::Int64 => Self::Long(v.as_int64().ok_or("invalid integer")?),
            ValueType::Double => Self::Real(v.as_double().ok_or("invalid double")?),
            ValueType::Array | ValueType::KeyValueList | ValueType::Bytes => {
                let text = json_value(v)?.to_string();
                Self::text(text.as_bytes(), budget)?
            }
        })
    }

    fn kind(&self) -> Option<Kind> {
        Some(match self {
            Self::Null => return None,
            Self::String(_) => Kind::String,
            Self::Long(_) => Kind::Long,
            Self::Real(_) => Kind::Real,
            Self::Boolean(_) => Kind::Boolean,
        })
    }
}

pub(super) struct Row {
    micros: i64,
    cells: BTreeMap<String, (u8, Cell)>,
    /// Column -> the attribute key it was renamed from, so two different keys can't silently share a column.
    origins: BTreeMap<String, String>,
    pub(super) size: usize,
}

impl Row {
    fn insert(
        &mut self,
        name: &str,
        layer: u8,
        cell: Cell,
        remaining: usize,
    ) -> Result<(), &'static str> {
        self.size += name.len() + 64;
        if let Cell::String(s) = &cell {
            self.size += s.len();
        }
        if self.size > remaining {
            return Err("projected input exceeds memory budget");
        }
        _ = self.cells.insert(name.into(), (layer, cell));
        Ok(())
    }

    fn add_record_fields(
        &mut self,
        record: &impl LogRecordView,
        remaining: usize,
    ) -> Result<(), &'static str> {
        if let Some(value) = record.body() {
            let cell = Cell::from_value(Some(&value), remaining.saturating_sub(self.size))?;
            self.insert("Body", 0, cell, remaining)?;
        }
        if let Some(text) = record.severity_text().filter(|s| !s.is_empty()) {
            let cell = Cell::text(text, remaining.saturating_sub(self.size))?;
            self.insert("SeverityText", 0, cell, remaining)?;
        }
        if let Some(number) = record.severity_number().filter(|&n| n != 0) {
            self.insert(
                "SeverityNumber",
                0,
                Cell::Long(i64::from(number)),
                remaining,
            )?;
        }
        Ok(())
    }

    fn add_layer<A: AttributeView>(
        &mut self,
        attrs: impl Iterator<Item = A>,
        layer: u8,
        remaining: usize,
    ) -> Result<(), &'static str> {
        for attr in attrs {
            let raw = attr.key();
            if raw.is_empty() || raw.len() > MAX_NAME_BYTES {
                return Err("invalid column name length");
            }
            let key = std::str::from_utf8(raw).map_err(|_| "invalid column name")?;
            if matches!(key, "Body" | "SeverityText" | "SeverityNumber") {
                continue; // Copies of the record fields (e.g. mdsd's body column); the record supplies these.
            }
            // Rename here, before the collision and schema checks, so they see the name that is written.
            let column = column_name(key);
            if column.len() > MAX_NAME_BYTES {
                return Err("invalid column name length");
            }
            let name = column.as_str();
            if self.origins.get(name).is_some_and(|origin| origin != key) {
                return Err("column name collision after normalization");
            }
            if let Some((source, _)) = self.cells.get(name) {
                if *source == layer {
                    return Err("duplicate attribute in winning source");
                }
                continue;
            }
            if self.cells.len() >= MAX_COLUMNS - 1 {
                return Err("too many columns");
            }
            let value = attr.value();
            let cell = Cell::from_value(value.as_ref(), remaining.saturating_sub(self.size))?;
            self.insert(name, layer, cell, remaining)?;
            _ = self.origins.insert(column.clone(), key.into());
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct Columns(BTreeMap<String, (String, Kind, String)>);

impl Columns {
    pub(super) fn would_extend(&self, row: &Row) -> bool {
        row.cells.iter().any(|(name, (_, cell))| {
            cell.kind().is_some() && !self.0.contains_key(&folded_column_name(name))
        })
    }

    fn compatible(&self, row: &Row) -> Result<bool, &'static str> {
        let mut names = std::collections::BTreeSet::new();
        let mut added = 0;
        let mut compatible = true;
        for (name, (_, cell)) in &row.cells {
            let folded = folded_column_name(name);
            // TODO: Complete Log Analytics column-name validation against the ingestion contract.
            if folded.starts_with('_')
                || !folded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || matches!(
                    folded.as_str(),
                    "timegenerated"
                        | "id"
                        | "billedsize"
                        | "isbillable"
                        | "invalidtimegenerated"
                        | "tenantid"
                        | "title"
                        | "type"
                        | "uniqueid"
                        | "kind"
                        | "time"
                        | "partition"
                )
            {
                return Err("invalid or reserved column name");
            }
            let known = self.0.get(&folded);
            // Record fields such as Body have no attribute key; they are stored with an empty origin.
            let origin = row.origins.get(name).map_or("", String::as_str);
            if !names.insert(folded)
                || known.is_some_and(|(old, _, old_origin)| old != name || old_origin != origin)
            {
                return Err("column name collision after normalization");
            }
            if let Some(kind) = cell.kind() {
                if let Some((_, old, _)) = known {
                    compatible &= *old == kind;
                } else {
                    added += 1;
                }
            }
        }
        if compatible && self.0.len() + added >= MAX_COLUMNS {
            return Err("learned schema exceeds column limit");
        }
        Ok(compatible)
    }

    pub(super) fn learn(&mut self, row: &Row) {
        for (name, (_, cell)) in &row.cells {
            if let Some(kind) = cell.kind() {
                _ = self
                    .0
                    .entry(folded_column_name(name))
                    .or_insert_with(|| {
                        let origin = row.origins.get(name).cloned().unwrap_or_default();
                        (name.clone(), kind, origin)
                    });
            }
        }
    }

    pub(super) fn batch(&self, rows: &[Row]) -> Result<RecordBatch, arrow::error::ArrowError> {
        let time = TimestampMicrosecondArray::from_iter_values(rows.iter().map(|r| r.micros))
            .with_timezone("UTC");
        let mut arrays: Vec<ArrayRef> = vec![Arc::new(time)];
        let mut fields = vec![Field::new(
            TIME,
            DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, Some("UTC".into())),
            false,
        )];
        for (name, kind, _) in self.0.values() {
            let cells = rows.iter().map(|r| r.cells.get(name).map(|(_, v)| v));
            let array: ArrayRef = match kind {
                Kind::String => Arc::new(StringArray::from_iter(cells.map(|v| match v {
                    Some(Cell::String(s)) => Some(s.as_str()),
                    _ => None,
                }))),
                Kind::Long => Arc::new(Int64Array::from_iter(cells.map(|v| match v {
                    Some(Cell::Long(x)) => Some(*x),
                    _ => None,
                }))),
                Kind::Real => Arc::new(Float64Array::from_iter(cells.map(|v| match v {
                    Some(Cell::Real(x)) => Some(*x),
                    _ => None,
                }))),
                Kind::Boolean => Arc::new(BooleanArray::from_iter(cells.map(|v| match v {
                    Some(Cell::Boolean(x)) => Some(*x),
                    _ => None,
                }))),
            };
            fields.push(Field::new(
                name.clone(),
                array.data_type().clone(),
                true,
            ));
            arrays.push(array);
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
    }
}

// Validate an input before attaching any of its rows to live deliveries. Only accepted
// rows extend the trial schema; a malformed input leaves the live schema untouched.
pub(super) async fn project(
    logs: &impl LogsDataView,
    schema: &Columns,
) -> Result<(Vec<Row>, u64), &'static str> {
    let mut trial = schema.clone();
    let mut rows = Vec::new();
    let mut skipped = 0;
    let mut remaining = MAX_INPUT_BYTES;
    for group in logs.resources() {
        let resource = group.resource();
        for scope_group in group.scopes() {
            let scope = scope_group.scope();
            for record in scope_group.log_records() {
                let processed = rows.len() + skipped as usize;
                if processed >= MAX_INPUT_ROWS {
                    return Err("input exceeds PoC row limit");
                }
                if processed > 0 && processed.is_multiple_of(128) {
                    tokio::task::yield_now().await;
                }
                // Many OTLP SDKs set only the observed time.
                let nanos = record
                    .time_unix_nano()
                    .filter(|t| *t != 0)
                    .or_else(|| record.observed_time_unix_nano().filter(|t| *t != 0))
                    .unwrap_or_else(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_nanos() as u64)
                    });
                let mut row = Row {
                    micros: (nanos / 1000) as i64,
                    size: 64,
                    cells: BTreeMap::new(),
                    origins: BTreeMap::new(),
                };
                row.add_record_fields(&record, remaining)?;
                row.add_layer(record.attributes(), 0, remaining)?;
                if let Some(scope) = &scope {
                    row.add_layer(scope.attributes(), 1, remaining)?;
                }
                if let Some(resource) = &resource {
                    row.add_layer(resource.attributes(), 2, remaining)?;
                }
                if trial.compatible(&row)? {
                    remaining = remaining
                        .checked_sub(row.size)
                        .ok_or("projected input exceeds memory budget")?;
                    trial.learn(&row);
                    rows.push(row);
                } else {
                    skipped += 1;
                }
            }
        }
    }
    Ok((rows, skipped))
}
