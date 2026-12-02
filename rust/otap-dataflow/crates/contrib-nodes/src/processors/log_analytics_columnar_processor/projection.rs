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
    pub(super) size: usize,
}

impl Row {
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
            let name = std::str::from_utf8(raw).map_err(|_| "invalid column name")?;
            if name == TIME {
                continue; // Only the event timestamp supplies this column.
            }
            if let Some((source, _)) = self.cells.get(name) {
                if *source == layer {
                    return Err("duplicate attribute in winning source");
                }
                continue;
            }
            if self.cells.len() >= MAX_COLUMNS - 1
                || name.starts_with('_')
                || !raw.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
                || matches!(
                    name.to_ascii_lowercase().as_str(),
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
                return Err("invalid or reserved column name, or too many columns");
            }
            self.size += raw.len() + 64;
            let value = attr.value();
            let cell = match value.as_ref().map(AnyValueView::value_type) {
                None | Some(ValueType::Empty) => Cell::Null,
                Some(ValueType::String) => {
                    let bytes = value
                        .as_ref()
                        .and_then(AnyValueView::as_string)
                        .ok_or("invalid string")?;
                    self.size = self.size.saturating_add(bytes.len());
                    if self.size > remaining {
                        return Err("projected input exceeds memory budget");
                    }
                    Cell::String(
                        std::str::from_utf8(bytes)
                            .map_err(|_| "invalid UTF-8 string")?
                            .into(),
                    )
                }
                Some(ValueType::Bool) => Cell::Boolean(
                    value
                        .as_ref()
                        .and_then(AnyValueView::as_bool)
                        .ok_or("invalid boolean")?,
                ),
                Some(ValueType::Int64) => Cell::Long(
                    value
                        .as_ref()
                        .and_then(AnyValueView::as_int64)
                        .ok_or("invalid integer")?,
                ),
                Some(ValueType::Double) => Cell::Real(
                    value
                        .as_ref()
                        .and_then(AnyValueView::as_double)
                        .ok_or("invalid double")?,
                ),
                _ => return Err("unsupported column value: expected a scalar"),
            };
            if self.size > remaining {
                return Err("projected input exceeds memory budget");
            }
            _ = self.cells.insert(name.into(), (layer, cell));
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct Columns(BTreeMap<String, (String, Kind)>);

impl Columns {
    fn compatible(&self, row: &Row) -> Result<bool, &'static str> {
        let mut names = std::collections::BTreeSet::new();
        let mut added = 0;
        let mut compatible = true;
        for (name, (_, cell)) in &row.cells {
            let folded = name.to_ascii_lowercase();
            let known = self.0.get(&folded);
            if !names.insert(folded) || known.is_some_and(|(old, _)| old != name) {
                return Err("case-insensitive column name collision");
            }
            if let Some(kind) = cell.kind() {
                if let Some((_, old)) = known {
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
                    .entry(name.to_ascii_lowercase())
                    .or_insert_with(|| (name.clone(), kind));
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
        for (name, kind) in self.0.values() {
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
            fields.push(Field::new(name, array.data_type().clone(), true));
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
                let nanos = record
                    .time_unix_nano()
                    .filter(|t| *t != 0)
                    .ok_or("missing event timestamp")?;
                let mut row = Row {
                    micros: (nanos / 1000) as i64,
                    size: 64,
                    cells: BTreeMap::new(),
                };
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
