// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Arrow encoding for Windows ETW logs.
//!
//! Converts [`EtwEventData`] into OTAP Arrow log record batches, following
//! the same builder pattern used by the Linux `user_events_receiver`.

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

use otel_arrow_dfe_pdata::encode::Result;
use otel_arrow_dfe_pdata::encode::record::{
    attributes::StrKeysAttributesRecordBatchBuilder, logs::LogsRecordBatchBuilder,
};
use otel_arrow_dfe_pdata::otap::{Logs, OtapArrowRecords};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;

use super::session::{CanonicalGuid, EtwAttributeValue, EtwEventData};

// -- ETW level -> OTel severity number mapping ---------------------------------

/// Map an ETW event level to the closest OpenTelemetry severity number.
///
/// ETW levels:
/// - 1 = Critical  -> OTEL FATAL  (21)
/// - 2 = Error     -> OTEL ERROR  (17)
/// - 3 = Warning   -> OTEL WARN   (13)
/// - 4 = Info      -> OTEL INFO   (9)
/// - 5 = Verbose   -> OTEL DEBUG  (5)
///
/// Unknown levels map to OTEL UNSPECIFIED (0).
const fn etw_level_to_otel_severity(level: u8) -> i32 {
    match level {
        1 => 21, // FATAL
        2 => 17, // ERROR
        3 => 13, // WARN
        4 => 9,  // INFO
        5 => 5,  // DEBUG
        _ => 0,  // UNSPECIFIED
    }
}

/// Map an ETW level to the `SeverityText`.
///
/// Per the OpenTelemetry logs data model, `SeverityText` is the original
/// string representation of the severity as it is known at the source, so this
/// returns the ETW level name (e.g. `"CRITICAL"`) rather than the OTel
/// severity short name (e.g. `"FATAL"`).
///
/// Level 0 (`LOG_ALWAYS`) is a filtering directive rather than a severity, but
/// its source name is still recorded here even though `SeverityNumber` maps to
/// UNSPECIFIED. Reserved (6-15) and provider-defined (16-255) levels have no
/// name standardized across providers, so they return `None`. The names match
/// the ETW mapping table in the OpenTelemetry logs data model appendix.
///
/// See the Windows `EVENT_DESCRIPTOR` documentation for the level semantics:
/// <https://learn.microsoft.com/en-us/windows/win32/api/evntprov/ns-evntprov-event_descriptor>
const fn etw_level_to_severity_text(level: u8) -> Option<&'static str> {
    match level {
        0 => Some("LOG_ALWAYS"),
        1 => Some("CRITICAL"),
        2 => Some("ERROR"),
        3 => Some("WARNING"),
        4 => Some("INFO"),
        5 => Some("VERBOSE"),
        // TODO: Manifest-based events can define their own levels in the
        // 16-255 range. We will need to handle the mapping for those once
        // manifest-based event support is implemented.
        _ => None,
    }
}

// -- Decoded field -> attribute value conversion -------------------------------

/// Typed attribute value for Arrow encoding.
enum AttrValue<'a> {
    Str(Cow<'a, str>),
    Int(i64),
    Double(f64),
    Bool(bool),
    Bytes(&'a [u8]),
    /// Rendered as the dashed string by [`format_guid`] when appended.
    Guid(CanonicalGuid),
}

/// Lowercase hex digits used when formatting GUID byte arrays.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Format a 16-byte canonical GUID into a fixed 36-byte stack buffer as
/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, avoiding a heap allocation.
///
/// The input is a [`CanonicalGuid`], whose bytes are already in big-endian
/// display order: any little-endian in-memory byte swap was performed once, at
/// the session boundary, when the value was produced. This function therefore
/// only renders hex digits and inserts the four dashes; it has no knowledge of
/// the source byte order and cannot double-swap a value that is already
/// canonical.
///
/// Returns the buffer, which is always ASCII, so it can be appended directly
/// as string bytes.
fn format_guid(guid: &CanonicalGuid) -> [u8; 36] {
    // Positions of the four '-' separators in the canonical GUID layout.
    const DASH_AT: [usize; 4] = [8, 13, 18, 23];

    let bytes = &guid.0;
    let mut out = [b'-'; 36];
    let mut src_idx = 0;
    let mut out_idx = 0;
    while out_idx < out.len() {
        if DASH_AT.contains(&out_idx) {
            // Leave the pre-filled '-' in place and advance past it.
            out_idx += 1;
            continue;
        }
        let byte = bytes[src_idx];
        out[out_idx] = HEX_DIGITS[(byte >> 4) as usize];
        out[out_idx + 1] = HEX_DIGITS[(byte & 0x0f) as usize];
        src_idx += 1;
        out_idx += 2;
    }
    out
}

/// Map a decoder-produced [`EtwAttributeValue`] to the encoder's borrowing
/// [`AttrValue`].
///
/// All type interpretation already happened in the decoder
/// (`session::interpret_field_value`), so this is an exhaustive, allocation-free
/// match -- adding a new [`EtwAttributeValue`] variant is a compile error here.
fn decode_field_value(value: &EtwAttributeValue) -> AttrValue<'_> {
    match value {
        EtwAttributeValue::Str(s) => AttrValue::Str(Cow::Borrowed(s)),
        EtwAttributeValue::Int(i) => AttrValue::Int(*i),
        EtwAttributeValue::Double(d) => AttrValue::Double(*d),
        EtwAttributeValue::Bool(b) => AttrValue::Bool(*b),
        EtwAttributeValue::Guid(guid) => AttrValue::Guid(*guid),
        EtwAttributeValue::Bytes(b) => AttrValue::Bytes(b),
    }
}

// -- Arrow records builder ----------------------------------------------------

/// Builder for creating Arrow record batches from ETW events.
pub(super) struct EtwArrowRecordsBuilder {
    curr_log_id: u16,
    logs: LogsRecordBatchBuilder,
    log_attrs: StrKeysAttributesRecordBatchBuilder<u16>,
}

impl Default for EtwArrowRecordsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl EtwArrowRecordsBuilder {
    /// Creates a new builder.
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            curr_log_id: 0,
            logs: LogsRecordBatchBuilder::new(),
            log_attrs: StrKeysAttributesRecordBatchBuilder::<u16>::new(),
        }
    }

    /// Returns the number of buffered log records.
    #[must_use]
    pub(super) const fn len(&self) -> u16 {
        self.curr_log_id
    }

    /// Returns true when the builder is empty.
    #[must_use]
    pub(super) const fn is_empty(&self) -> bool {
        self.curr_log_id == 0
    }

    /// Appends an ETW event as an OTAP log record.
    ///
    /// The ETW event timestamp has already been converted from QPC ticks to
    /// Unix epoch nanoseconds by the session callback thread using a
    /// reference point captured at session start.
    pub(super) fn append(&mut self, event: &EtwEventData) {
        let timestamp = event.timestamp as i64;

        self.logs.append_time_unix_nano(timestamp);

        // Body: for ETW events we leave body empty (no single "message"
        // field in the general case).  Decoded fields go into attributes.
        self.logs.body.append_null();

        // Severity from ETW level. The severity number is always emitted;
        // unmapped levels resolve to UNSPECIFIED (0). The `SeverityText`
        // carries the original ETW level name as known at the source and is
        // emitted even when the number is UNSPECIFIED (e.g. level 0 ->
        // "LOG_ALWAYS"), per the OpenTelemetry logs data model.
        let severity = etw_level_to_otel_severity(event.level);
        self.logs.append_severity_number(Some(severity));
        self.logs
            .append_severity_text(etw_level_to_severity_text(event.level).map(str::as_bytes));

        self.logs.append_id(Some(self.curr_log_id));

        // Event name: prefer the TDH event name (e.g. "AppStarted") over
        // the numeric event ID.  Fall back to "etw.<event_id>" for
        // manifest-based events where TDH doesn't provide a name.
        if event.event_name.is_empty() {
            let fallback = format!("etw.{}", event.event_id);
            self.logs.append_event_name(Some(fallback.as_bytes()));
        } else {
            self.logs
                .append_event_name(Some(event.event_name.as_bytes()));
        }

        // Attributes: ETW header metadata
        self.append_attr("etw.event.id", AttrValue::Int(i64::from(event.event_id)));
        // Preserve the raw ETW level so the severity mapping remains
        // reversible (levels 0 and 6-255 map to UNSPECIFIED but the original
        // value is retained here).  See the ETW mapping in the OpenTelemetry
        // logs data model appendix.
        self.append_attr("etw.level", AttrValue::Int(i64::from(event.level)));
        self.append_attr("etw.opcode", AttrValue::Int(i64::from(event.opcode)));
        self.append_attr("etw.version", AttrValue::Int(i64::from(event.version)));
        self.append_attr(
            "etw.keywords",
            AttrValue::Int(event.keywords.min(i64::MAX as u64) as i64),
        );
        self.append_attr(
            "etw.process.id",
            AttrValue::Int(i64::from(event.process_id)),
        );
        self.append_attr("etw.thread.id", AttrValue::Int(i64::from(event.thread_id)));

        // Provider GUID as a dashed string (e.g. "d2387720-2907-5677-8625-c1bdc4155197").
        self.append_attr("etw.provider.id", AttrValue::Guid(event.provider_id));
        if let Some(provider_name) = event.provider_name.as_deref() {
            self.append_attr(
                "etw.provider.name",
                AttrValue::Str(Cow::Borrowed(provider_name)),
            );
        }

        // Activity ID -- only emit when non-zero (provider set a correlation ID)
        if !event.activity_id.is_zero() {
            self.append_attr("etw.activity.id", AttrValue::Guid(event.activity_id));
        }

        // TODO(etw-container-id-resolution): This is an ETW-assigned grouping key,
        // not the runtime container ID. Resolve it to `container.id` (via the
        // process session and the HCS compute system) in a separate design/PR.
        if let Some(id) = &event.source_container_id {
            self.append_attr("etw.container.id", AttrValue::Str(Cow::Borrowed(id)));
        }

        // Attributes: TDH-decoded fields
        for field in &event.decoded_fields {
            if field.name.is_empty() {
                continue;
            }
            let value = decode_field_value(&field.value);
            self.append_attr(&field.name, value);
        }

        self.curr_log_id += 1;
    }

    /// Append a single attribute key-value pair.
    fn append_attr(&mut self, key: &str, value: AttrValue<'_>) {
        self.log_attrs.append_key(key);
        match value {
            AttrValue::Str(s) => self.log_attrs.any_values_builder.append_str(s.as_bytes()),
            AttrValue::Int(i) => self.log_attrs.any_values_builder.append_int(i),
            AttrValue::Double(d) => self.log_attrs.any_values_builder.append_double(d),
            AttrValue::Bool(b) => self.log_attrs.any_values_builder.append_bool(b),
            // Rendered into a stack buffer: no per-GUID heap allocation.
            AttrValue::Guid(guid) => self
                .log_attrs
                .any_values_builder
                .append_str(&format_guid(&guid)),
            AttrValue::Bytes(b) => {
                // Encode raw bytes as a lowercase hex string for observability.
                // Manual lookup into a single buffer avoids the per-byte
                // `format!` allocation and the intermediate `String`.
                let mut hex = Vec::with_capacity(b.len() * 2);
                for &byte in b {
                    hex.push(HEX_DIGITS[(byte >> 4) as usize]);
                    hex.push(HEX_DIGITS[(byte & 0x0f) as usize]);
                }
                self.log_attrs.any_values_builder.append_str(&hex);
            }
        }
        self.log_attrs.append_parent_id(&self.curr_log_id);
    }

    /// Builds the Arrow record batch from buffered ETW events.
    pub(super) fn build(mut self) -> Result<OtapArrowRecords> {
        let log_record_count = self.curr_log_id.into();

        // Set observed_time to the current wall-clock time at build (flush)
        // time, matching the syslog receiver pattern.  This represents when
        // the collector processed the batch, not when the events occurred.
        let observed_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64;
        self.logs
            .append_observed_time_unix_nano_n(observed_time, log_record_count);

        // Batch-fill fields that are uniform across all records in the batch.
        self.logs.append_flags_n(None, log_record_count);
        _ = self.logs.append_trace_id_n(None, log_record_count);
        _ = self.logs.append_span_id_n(None, log_record_count);

        // All logs belong to the same resource and scope.  Fill in the
        // required row-aligned placeholder arrays.
        self.logs.resource.append_id_n(0, log_record_count);
        self.logs
            .resource
            .append_schema_url_n(None, log_record_count);
        self.logs
            .resource
            .append_dropped_attributes_count_n(0, log_record_count);

        self.logs.scope.append_id_n(0, log_record_count);
        self.logs.scope.append_name_n(None, log_record_count);
        self.logs.scope.append_version_n(None, log_record_count);
        self.logs
            .scope
            .append_dropped_attributes_count_n(0, log_record_count);

        self.logs.append_schema_url_n(None, log_record_count);
        self.logs
            .append_dropped_attributes_count_n(0, log_record_count);

        let mut otap_batch = OtapArrowRecords::Logs(Logs::default());
        otap_batch.set(ArrowPayloadType::Logs, self.logs.finish()?)?;

        let log_attrs_rb = self.log_attrs.finish()?;
        if log_attrs_rb.num_rows() > 0 {
            otap_batch.set(ArrowPayloadType::LogAttrs, log_attrs_rb)?;
        }

        Ok(otap_batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receivers::etw_receiver::session::{
        CanonicalGuid, DecodedField, EtwAttributeValue, EtwEventData,
    };

    fn test_event() -> EtwEventData {
        EtwEventData {
            provider_id: CanonicalGuid([0u8; 16]),
            provider_name: Some("Test.Provider".to_string()),
            timestamp: 123456789,
            process_id: 1234,
            thread_id: 5678,
            event_id: 42,
            opcode: 0,
            version: 1,
            level: 4, // Information
            keywords: 0xFF,
            event_name: "TestEvent".to_string(),
            activity_id: CanonicalGuid([0u8; 16]),
            source_container_id: None,
            decoded_fields: vec![
                DecodedField {
                    name: "ProcessId".to_string(),
                    value: EtwAttributeValue::Int(1234),
                },
                DecodedField {
                    name: "FileName".to_string(),
                    value: EtwAttributeValue::Str("test.exe".to_string()),
                },
            ],
        }
    }

    #[test]
    fn build_creates_logs_and_attributes_batches() {
        let mut builder = EtwArrowRecordsBuilder::new();
        builder.append(&test_event());

        let batch = builder.build().expect("build succeeds");
        let logs_rb = batch
            .get(ArrowPayloadType::Logs)
            .expect("logs batch present");
        let attrs_rb = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");

        assert_eq!(logs_rb.num_rows(), 1);
        // 9 header attrs (event_id, level, opcode, version, keywords,
        // process_id, thread_id, provider_id, provider_name) + 2 decoded
        // fields = 11 rows.
        // (event_name is carried in the OTAP `event_name` log-record column,
        // not duplicated as an attribute; activity_id is all zeros so it's
        // omitted.)
        assert_eq!(attrs_rb.num_rows(), 11);
    }

    /// Scenario: An ETW event carries a provider name resolved at session
    /// startup.
    /// Guarantees: The Arrow log attributes include the exact provider name
    /// under `etw.provider.name`.
    #[test]
    fn provider_name_is_emitted_when_available() {
        use arrow::array::{Array, DictionaryArray, StringArray};
        use arrow::datatypes::{UInt8Type, UInt16Type};

        let mut builder = EtwArrowRecordsBuilder::new();
        builder.append(&test_event());
        let batch = builder.build().expect("build succeeds");
        let attrs = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");
        let keys = attrs
            .column_by_name("key")
            .expect("key column present")
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .expect("key is dictionary-encoded");
        let key_values = keys
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("key values are strings");
        let strings = attrs
            .column_by_name("str")
            .expect("str column present")
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .expect("str is dictionary-encoded");
        let string_values = strings
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("str values are strings");

        let provider_name = (0..attrs.num_rows()).find_map(|row| {
            let key = key_values.value(keys.key(row)?);
            (key == "etw.provider.name")
                .then(|| string_values.value(strings.key(row).expect("provider name value")))
        });
        assert_eq!(provider_name, Some("Test.Provider"));
    }

    /// Scenario: A GUID-only ETW provider has no configured provider name.
    /// Guarantees: The event still encodes successfully with
    /// `etw.provider.id` and omits only `etw.provider.name`.
    #[test]
    fn provider_name_is_omitted_when_unavailable() {
        let mut event = test_event();
        event.provider_name = None;
        event.decoded_fields.clear();

        let mut builder = EtwArrowRecordsBuilder::new();
        builder.append(&event);
        let batch = builder.build().expect("build succeeds");
        let attrs = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");
        assert_eq!(attrs.num_rows(), 8);
    }

    /// Scenario: One batch contains events from container A, the host (no
    /// container ID), container B, and container A again.
    /// Guarantees: Each container event gets its own `etw.container.id` on its
    /// own record, the host event gets none, and `container.id` is not emitted.
    #[test]
    fn source_container_identity_is_per_event() {
        use arrow::array::{Array, StringArray, UInt16Array};
        use arrow::datatypes::DataType;

        let mut builder = EtwArrowRecordsBuilder::new();
        for id in [
            Some("container-a"),
            None,
            Some("container-b"),
            Some("container-a"),
        ] {
            let mut event = test_event();
            event.source_container_id = id.map(str::to_owned);
            builder.append(&event);
        }
        let batch = builder.build().expect("mixed batch builds");
        assert!(batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        let attrs = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("log attributes");
        let keys = arrow::compute::cast(attrs.column_by_name("key").unwrap(), &DataType::Utf8)
            .expect("decode keys");
        let keys = keys.as_any().downcast_ref::<StringArray>().unwrap();
        let values = arrow::compute::cast(attrs.column_by_name("str").unwrap(), &DataType::Utf8)
            .expect("decode strings");
        let values = values.as_any().downcast_ref::<StringArray>().unwrap();
        let parents = arrow::compute::cast(
            attrs.column_by_name("parent_id").unwrap(),
            &DataType::UInt16,
        )
        .expect("decode parent IDs");
        let parents = parents.as_any().downcast_ref::<UInt16Array>().unwrap();
        let mut identities = Vec::new();
        for row in 0..attrs.num_rows() {
            assert_ne!(keys.value(row), "container.id");
            if keys.value(row) == "etw.container.id" {
                assert!(!values.is_null(row));
                identities.push((parents.value(row), values.value(row)));
            }
        }
        assert_eq!(
            identities,
            [(0, "container-a"), (2, "container-b"), (3, "container-a")]
        );
    }

    #[test]
    fn severity_mapping() {
        assert_eq!(etw_level_to_otel_severity(1), 21); // FATAL
        assert_eq!(etw_level_to_otel_severity(2), 17); // ERROR
        assert_eq!(etw_level_to_otel_severity(3), 13); // WARN
        assert_eq!(etw_level_to_otel_severity(4), 9); // INFO
        assert_eq!(etw_level_to_otel_severity(5), 5); // DEBUG
        assert_eq!(etw_level_to_otel_severity(0), 0); // UNSPECIFIED
        assert_eq!(etw_level_to_otel_severity(255), 0); // Unknown
    }

    #[test]
    fn severity_text_matches_data_model_mapping() {
        // SeverityText carries the original ETW level name per the
        // OpenTelemetry logs data model appendix ETW mapping table.
        assert_eq!(etw_level_to_severity_text(0), Some("LOG_ALWAYS"));
        assert_eq!(etw_level_to_severity_text(1), Some("CRITICAL"));
        assert_eq!(etw_level_to_severity_text(2), Some("ERROR"));
        assert_eq!(etw_level_to_severity_text(3), Some("WARNING"));
        assert_eq!(etw_level_to_severity_text(4), Some("INFO"));
        assert_eq!(etw_level_to_severity_text(5), Some("VERBOSE"));
        // Reserved (6-15) and provider-defined (16-255) levels have no
        // standardized name.
        assert_eq!(etw_level_to_severity_text(6), None);
        assert_eq!(etw_level_to_severity_text(200), None);
    }

    #[test]
    fn unspecified_severity_preserves_raw_level() {
        use arrow::array::{Array, DictionaryArray, Int32Array, Int64Array, StringArray};
        use arrow::datatypes::{UInt8Type, UInt16Type};

        // An ETW level outside the documented 1-5 range (e.g. 200) maps to
        // OTel UNSPECIFIED, so the severity number is emitted as 0 and no
        // severity text is emitted.
        assert_eq!(etw_level_to_otel_severity(200), 0);
        assert_eq!(etw_level_to_severity_text(200), None);

        let mut event = test_event();
        event.level = 200;

        let mut builder = EtwArrowRecordsBuilder::new();
        builder.append(&event);
        let batch = builder.build().expect("build succeeds");

        // The severity maps to UNSPECIFIED, so the logs batch carries a
        // severity number of 0.
        let logs_rb = batch
            .get(ArrowPayloadType::Logs)
            .expect("logs batch present");
        if let Some(severity) = logs_rb.column_by_name("severity_number") {
            // The column may be dictionary-encoded, so cast to a plain Int32
            // array before inspecting the value.
            let severity = arrow::compute::cast(severity, &arrow::datatypes::DataType::Int32)
                .expect("cast severity_number to i32");
            let severity = severity
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("severity_number is i32");
            assert!(
                !severity.is_null(0),
                "UNSPECIFIED severity must still emit a severity number"
            );
            assert_eq!(
                severity.value(0),
                0,
                "UNSPECIFIED severity number must be 0"
            );
        }

        // The raw ETW level is still recoverable from the `etw.level`
        // attribute, even though the severity mapping discarded it.
        let attrs_rb = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");

        let key_dict = attrs_rb
            .column_by_name("key")
            .expect("key column present")
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .expect("key is dictionary-encoded");
        let key_values = key_dict
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("key dictionary values are strings");

        let int_dict = attrs_rb
            .column_by_name("int")
            .expect("int column present")
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .expect("int is dictionary-encoded");
        let int_values = int_dict
            .values()
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("int dictionary values are i64");

        let mut recovered_level = None;
        for row in 0..attrs_rb.num_rows() {
            let key = key_values.value(key_dict.key(row).expect("key index"));
            if key == "etw.level" {
                let int_idx = int_dict.key(row).expect("etw.level has an int value");
                recovered_level = Some(int_values.value(int_idx));
                break;
            }
        }

        assert_eq!(
            recovered_level,
            Some(200),
            "raw ETW level should be recoverable from the etw.level attribute"
        );
    }

    #[test]
    fn empty_builder_is_empty() {
        let builder = EtwArrowRecordsBuilder::new();
        assert!(builder.is_empty());
        assert_eq!(builder.len(), 0);
    }

    #[test]
    fn len_increments_on_append() {
        let mut builder = EtwArrowRecordsBuilder::new();
        builder.append(&test_event());
        assert_eq!(builder.len(), 1);
        assert!(!builder.is_empty());
        builder.append(&test_event());
        assert_eq!(builder.len(), 2);
    }

    #[test]
    fn empty_decoded_fields_still_has_header_attrs() {
        let mut builder = EtwArrowRecordsBuilder::new();
        let mut event = test_event();
        event.decoded_fields.clear();
        builder.append(&event);

        let batch = builder.build().expect("build succeeds");
        let attrs_rb = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");
        // 9 header attributes (event_id, level, opcode, version, keywords,
        // process_id, thread_id, provider_id, provider_name); event_name is
        // carried in the OTAP `event_name` log-record column; activity_id is
        // zero -> omitted.
        assert_eq!(attrs_rb.num_rows(), 9);
    }

    #[test]
    fn skip_empty_field_names() {
        let mut builder = EtwArrowRecordsBuilder::new();
        let mut event = test_event();
        event.decoded_fields = vec![DecodedField {
            name: String::new(),
            value: EtwAttributeValue::Int(42),
        }];
        builder.append(&event);

        let batch = builder.build().expect("build succeeds");
        let attrs_rb = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");
        // 9 header attributes; the empty-named field is skipped
        assert_eq!(attrs_rb.num_rows(), 9);
    }

    /// Scenario: An event carries distinct provider, activity, and payload
    /// GUIDs; the payload GUID is a decoded `Guid` field holding the canonical
    /// bytes of `fb66daf4-b995-48fe-b7da-1a7d724a3036`, as the decoder produces
    /// for a 16-byte `guid` payload field.
    /// Guarantees: `etw.provider.id`, `etw.activity.id`, and the payload field
    /// are each emitted as a string attribute holding the standard lowercase
    /// dashed GUID text, so a search for the GUID a producer logged matches.
    #[test]
    fn guid_attributes_are_emitted_as_dashed_strings() {
        use arrow::array::{Array, StringArray};
        use arrow::datatypes::DataType;

        // Display order is the big-endian bytes of the GUID read as one
        // 128-bit number.
        let mut event = test_event();
        event.provider_id =
            CanonicalGuid(0xd2387720_2907_5677_8625_c1bdc4155197_u128.to_be_bytes());
        event.activity_id =
            CanonicalGuid(0x1c95126e_7eea_49a9_a3fe_a378b03ddb4d_u128.to_be_bytes());
        event.decoded_fields = vec![DecodedField {
            name: "CorrelationId".to_string(),
            value: EtwAttributeValue::Guid(CanonicalGuid(
                0xfb66daf4_b995_48fe_b7da_1a7d724a3036_u128.to_be_bytes(),
            )),
        }];

        let mut builder = EtwArrowRecordsBuilder::new();
        builder.append(&event);
        let batch = builder.build().expect("build succeeds");
        let attrs = batch
            .get(ArrowPayloadType::LogAttrs)
            .expect("attrs batch present");
        let keys = arrow::compute::cast(attrs.column_by_name("key").unwrap(), &DataType::Utf8)
            .expect("decode keys");
        let keys = keys.as_any().downcast_ref::<StringArray>().unwrap();
        let values = arrow::compute::cast(attrs.column_by_name("str").unwrap(), &DataType::Utf8)
            .expect("decode strings");
        let values = values.as_any().downcast_ref::<StringArray>().unwrap();
        let str_attr = |key: &str| {
            let row = (0..attrs.num_rows()).find(|&row| keys.value(row) == key)?;
            (!values.is_null(row)).then(|| values.value(row))
        };

        assert_eq!(
            str_attr("etw.provider.id"),
            Some("d2387720-2907-5677-8625-c1bdc4155197")
        );
        assert_eq!(
            str_attr("etw.activity.id"),
            Some("1c95126e-7eea-49a9-a3fe-a378b03ddb4d")
        );
        assert_eq!(
            str_attr("CorrelationId"),
            Some("fb66daf4-b995-48fe-b7da-1a7d724a3036")
        );
    }

    // Scenario: a typed GUID produced at the session boundary via
    //           `CanonicalGuid::from(one_collect::Guid::from_u128(..))` is
    //           rendered by `format_guid`.
    // Guarantees: the typed value flows through to the canonical dashed hex
    //             string unchanged (dashes at positions 8/13/18/23), pinning
    //             the typed-value -> canonical-string contract so a future
    //             canonical-byte producer cannot be silently byte-swapped
    //             again.
    #[test]
    fn format_guid_renders_canonical_from_typed_guid() {
        use one_collect::Guid;

        // `Guid::from_u128` maps the u128's big-endian bits into the GUID
        // fields, so `CanonicalGuid::from` yields exactly the u128's
        // big-endian bytes -- the canonical display order.
        let guid = CanonicalGuid::from(Guid::from_u128(0x1c95126e_7eea_49a9_a3fe_a378b03ddb4d));
        let formatted = format_guid(&guid);
        let s = core::str::from_utf8(&formatted).expect("format_guid emits ASCII");

        assert_eq!(s, "1c95126e-7eea-49a9-a3fe-a378b03ddb4d");
    }

    // Scenario: format_guid is fed the all-zero canonical GUID.
    // Guarantees: every hex digit is '0' and the four dashes remain at their
    //             canonical positions, covering the zero/edge case.
    #[test]
    fn format_guid_all_zero() {
        let formatted = format_guid(&CanonicalGuid([0u8; 16]));
        let s = core::str::from_utf8(&formatted).expect("format_guid emits ASCII");
        assert_eq!(s, "00000000-0000-0000-0000-000000000000");
    }
}
