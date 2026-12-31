// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded, transactional JSON-to-log mapping without HTTP or Arrow dependencies.
//!
//! `CompiledEndpoint::map_event` orchestrates admission and mapping for one
//! already-parsed event; `Mapper` owns its disposable output and work allowance.

#![allow(dead_code)] // Runtime integration is deliberately deferred.

use super::config::{
    EventAction, EventNameValidation, ExpectedType, FieldRule, LengthExceeded, MappingTarget,
    OnMissing, ScopeField, ScopeSplit, UnmappedMode, Validation, ValidationFailure, ValueTransform,
    split_dash_semver,
};
use super::data_limits::{Budget, Limits, inspect_json, json_size};
use super::error::MappingError;
use super::field_mapping::{CompiledEndpoint, CompiledRule, pattern_matches, validate_match_field};
use super::ikey_filter::FilterVerdict;
use serde::Serialize;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Typed per-event staging representation consumed by the later Arrow builder.
/// Rejection discards it without leaving a partially appended shared Arrow row.
#[derive(Debug, Default, PartialEq, Serialize)]
pub(crate) struct MappedLog {
    pub event_name: Option<String>,
    pub time_unix_nano: Option<u64>,
    pub observed_time_unix_nano: Option<u64>,
    pub trace_id: Option<[u8; 16]>,
    pub span_id: Option<[u8; 8]>,
    pub flags: Option<u32>,
    pub severity_number: Option<i32>,
    pub severity_text: Option<String>,
    pub scope_name: Option<String>,
    pub scope_version: Option<String>,
    pub attributes: BTreeMap<String, Value>,
    pub resource: BTreeMap<String, Value>,
    pub body: Option<Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DropReason {
    InstrumentationKey,
    EventName,
    Override,
}

#[derive(Debug, PartialEq)]
#[allow(variant_size_differences)] // Accepted data is boxed; drops have no log allocation.
pub(crate) enum MappingOutcome {
    Accepted(Box<MappedLog>),
    Dropped(DropReason),
}

/// Immutable request metadata, normalized once and reused for all request events.
#[derive(Debug, Default)]
pub(crate) struct MappingContext {
    headers: BTreeMap<String, Value>,
    origin: Option<String>,
    work: usize,
}

impl MappingContext {
    /// Normalize decoded header names, rejecting duplicates before event processing.
    /// Cache their byte cost; every event still consumes its own work allowance.
    pub fn new(
        headers: BTreeMap<String, String>,
        origin: Option<String>,
        limits: Limits,
    ) -> Result<Self, MappingError> {
        let mut budget = Budget::new(limits.work);
        let mut normalized = BTreeMap::new();
        for (mut key, value) in headers {
            budget.charge(key.len() + value.len() + 1)?;
            key.make_ascii_lowercase();
            if normalized.insert(key, Value::String(value)).is_some() {
                return Err(MappingError::Rejected(
                    "duplicate case-insensitive header".into(),
                ));
            }
        }
        if let Some(origin) = &origin {
            budget.charge(origin.len())?;
        }
        Ok(Self {
            headers: normalized,
            origin,
            work: limits.work - budget.remaining(),
        })
    }
}

impl CompiledEndpoint {
    /// Map an already-parsed event, returning a complete log, explicit drop or error.
    ///
    /// The caller must bound encoded/decompressed input and parsing allocations.
    /// Processing order:
    /// 1. Inspect the input and charge the prepared request metadata.
    /// 2. Select overrides from the base event name, then apply iKey policy.
    /// 3. Inject selected-rule defaults and map fields into disposable staging.
    /// 4. Check the emitted name and final size before returning an accepted log.
    ///
    /// Admission precedes defaults and remapping so they cannot change the name
    /// used to select policy. Field validation stays with the mapping traversal.
    pub fn map_event(
        &self,
        event: &Value,
        context: &MappingContext,
    ) -> Result<MappingOutcome, MappingError> {
        let mut budget = Budget::new(self.limits.work);
        let mut nodes = inspect_json(event, self.limits, &mut budget)?;
        if !event.is_object() {
            return Err(MappingError::Rejected("expected a JSON object".into()));
        }
        let event_limit = self
            .config
            .max_event_size
            .unwrap_or(usize::MAX)
            .min(budget.remaining());
        let event_bytes = json_size(event, event_limit)?;
        budget.charge(event_bytes)?;

        budget.charge(context.work)?;
        // Select overrides from the base event-name transform, before key remapping.
        let mut selector = None;
        for rule in &self.rules {
            if let Some(target @ MappingTarget::EventName { .. }) = &rule.rule.target
                && let Some(value) = resolve(event, &rule.path, &mut budget)?
            {
                let value = validate_and_coerce(value, rule.rule.validate.as_ref(), &mut budget)?;
                if let Some(value) = value {
                    selector = Some(event_name(target, &value, event, &mut budget, self.limits)?);
                    break;
                }
            }
        }
        budget.charge(self.event_pattern_work)?;
        let selected = selector.as_deref().and_then(|name| {
            self.overrides
                .iter()
                .find(|entry| pattern_matches(&entry.pattern, name))
        });
        if let Some(entry) = selected {
            match entry.action {
                EventAction::Drop => return Ok(MappingOutcome::Dropped(DropReason::Override)),
                EventAction::Reject => return Err(MappingError::RejectedPayload),
                EventAction::Accept => {}
            }
        }
        let key = event
            .get("iKey")
            .and_then(Value::as_str)
            .or_else(|| context.headers.get("apikey").and_then(Value::as_str));
        let remap = if let Some(validator) = &self.ikey_validator {
            budget.charge(validator.comparison_work())?;
            match validator.check(key, selector.as_deref(), context.origin.as_deref()) {
                FilterVerdict::Accept => None,
                FilterVerdict::AcceptRemap(key) => Some(key),
                FilterVerdict::Ignore => {
                    return Ok(MappingOutcome::Dropped(DropReason::InstrumentationKey));
                }
                FilterVerdict::Reject => {
                    return Err(MappingError::Rejected("instrumentation key policy".into()));
                }
                FilterVerdict::RejectUnauthorized => return Err(MappingError::Unauthorized),
            }
        } else {
            None
        };
        let rules = selected.map_or(self.rules.as_slice(), |entry| entry.rules.as_slice());
        let ancestor_constraints = selected.map_or(self.ancestor_constraints.as_slice(), |entry| {
            entry.ancestor_constraints.as_slice()
        });
        let mut logical = Cow::Borrowed(event);
        // Inject defaults before the single mapping pass, so nested defaults
        // obey the same validation, allowed-key and unmapped policies.
        for rule in rules {
            if let Some(required) = &rule.rule.required
                && resolve(&logical, &rule.path, &mut budget)?.is_none()
            {
                match required.on_missing {
                    OnMissing::Reject => {
                        return Err(MappingError::Rejected(format!(
                            "missing required field {}",
                            rule.path.join(".")
                        )));
                    }
                    OnMissing::Default => {
                        let default = required
                            .default_value
                            .as_ref()
                            .ok_or_else(|| MappingError::Config("missing default value".into()))?;
                        budget.charge(json_size(default, budget.remaining())?)?;
                        if matches!(logical, Cow::Borrowed(_)) {
                            budget.charge(event_bytes)?;
                        }
                        if !insert_default(
                            logical.to_mut(),
                            &rule.path,
                            default,
                            self.limits,
                            &mut budget,
                            &mut nodes,
                            1,
                        )? {
                            return Err(MappingError::Rejected(
                                "default field has a non-object parent".into(),
                            ));
                        }
                    }
                }
            }
        }
        let mut state = Mapper {
            endpoint: self,
            ancestor_constraints,
            event,
            budget,
            output: MappedLog::default(),
            remaining: self.limits.output_bytes,
            attributes: 0,
            unmapped: Vec::new(),
            remap: remap.as_deref(),
        };
        // Environment < header mappings < event mappings. Separate namespaces
        // prevent resource attributes from overwriting log attributes.
        state.reserve_output_bytes(json_size(&state.output, state.remaining)?)?;
        for (key, value) in &self.env_resource_attrs {
            state.write_attribute(true, key, value)?;
        }
        for mapping in &self.config.header_mappings {
            let header = &mapping.header;
            state.budget.charge(header.len().saturating_add(1))?;
            if let Some(value) = context.headers.get(header) {
                let replacement;
                let value = if header == "apikey"
                    && let Some(remap) = &remap
                {
                    replacement = Value::String(remap.clone());
                    &replacement
                } else {
                    value
                };
                state.write_target(&mapping.target, value, std::slice::from_ref(header), None)?;
            }
        }
        let (body, _) = state.map_value(&logical, &mut Vec::new(), rules, false)?;
        state.output.body = body;
        if self.config.unmapped.mode == UnmappedMode::Attribute && !state.unmapped.is_empty() {
            let paths = Value::Array(std::mem::take(&mut state.unmapped));
            state.write_attribute(false, &self.config.unmapped.attribute_key, &paths)?;
        }
        if let Some(name) = &state.output.event_name {
            validate_name(name, &self.config.event_name_validation)?;
            // Defaults, overrides or duplicate dotted/nested representations must
            // not emit a name different from the one used for admission policy.
            if (!self.overrides.is_empty() || self.ikey_validator.is_some())
                && selector.as_deref() != Some(name.as_str())
            {
                return Err(MappingError::Rejected(
                    "mapped event name differs from the policy-selected event name".into(),
                ));
            }
            if self
                .config
                .drop_events
                .iter()
                .any(|p| pattern_matches(p, name))
            {
                return Ok(MappingOutcome::Dropped(DropReason::EventName));
            }
        }
        // Every allocation above is charged before emission; this also guards
        // the final representation, including structural overhead.
        _ = json_size(&state.output, self.limits.output_bytes)?;
        Ok(MappingOutcome::Accepted(Box::new(state.output)))
    }
}

struct Mapper<'a> {
    endpoint: &'a CompiledEndpoint,
    ancestor_constraints: &'a [usize],
    event: &'a Value,
    budget: Budget,
    output: MappedLog,
    remaining: usize,
    attributes: usize,
    unmapped: Vec<Value>,
    remap: Option<&'a str>,
}

impl Mapper<'_> {
    fn reserve_output_bytes(&mut self, bytes: usize) -> Result<(), MappingError> {
        self.budget.charge(bytes)?;
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(MappingError::Limit("output bytes"))?;
        Ok(())
    }

    fn write_attribute(
        &mut self,
        resource: bool,
        key: &str,
        value: &Value,
    ) -> Result<(), MappingError> {
        let exists = if resource {
            self.output.resource.contains_key(key)
        } else {
            self.output.attributes.contains_key(key)
        };
        if !exists {
            if self.attributes >= self.endpoint.limits.attributes {
                return Err(MappingError::Limit("attribute count"));
            }
            self.attributes += 1;
        }
        let bytes = json_size(value, self.remaining)? + json_size(&key, self.remaining)? + 2;
        self.reserve_output_bytes(bytes)?;
        let attributes = if resource {
            &mut self.output.resource
        } else {
            &mut self.output.attributes
        };
        _ = attributes.insert(key.to_owned(), value.clone());
        Ok(())
    }

    /// Map one value recursively, writing explicit targets directly to the staged log.
    ///
    /// The returned pair contains its unmapped body contribution and the retained
    /// original source used for filtered_item_size. These are independent of target writes.
    /// Mapped or dropped containers suppress unmapped descendants, but explicit child
    /// rules still run. A mapped container retains its whole original source once;
    /// a dropped container retains only descendants admitted by their own mappings.
    /// Defaults, coercion, truncation and remapping never change the retained source.
    fn map_value(
        &mut self,
        original: &Value,
        path: &mut Vec<String>,
        rules: &[CompiledRule],
        suppress_unmapped: bool,
    ) -> Result<(Option<Value>, Option<Value>), MappingError> {
        let suppress_unmapped = self.apply_ancestor_constraints(path, rules, suppress_unmapped)?;
        let replacement;
        let mut value = if let Some(remap) = self.remap.filter(|_| path.as_slice() == ["iKey"]) {
            replacement = Value::String(remap.to_owned());
            &replacement
        } else {
            original
        };
        let matched = self.find_matching_rule(path, rules)?;
        let validated;
        if let Some(compiled) = matched {
            let rule = &compiled.rule;
            validated = self.validate_field(value, rule)?;
            let Some(validated) = validated.as_ref() else {
                return Ok((None, None));
            };
            let consumed = rule.consumes_value();
            self.apply_rule_targets(compiled, validated, path)?;
            if consumed {
                if let Value::Object(map) = value {
                    _ = self.map_object_fields(map, path, rules, true)?;
                }
                let retained = self.clone_source_for_size_tracking(path)?;
                return Ok((None, retained));
            }
            if rule.drops_unmapped_descendants() {
                if let Value::Object(map) = value {
                    return self.map_object_fields(map, path, rules, true);
                }
                return Ok((None, None));
            }
            value = validated;
        }
        if let Value::Object(map) = value {
            return self.map_object_fields(map, path, rules, suppress_unmapped);
        }
        if suppress_unmapped {
            Ok((None, None))
        } else {
            self.handle_unmapped_value(value, path)
        }
    }

    fn apply_ancestor_constraints(
        &mut self,
        path: &[String],
        rules: &[CompiledRule],
        mut suppress_unmapped: bool,
    ) -> Result<bool, MappingError> {
        self.budget
            .charge(1 + path.iter().map(String::len).sum::<usize>())?;
        for (depth, _) in path.iter().flat_map(|key| key.split('.')).enumerate() {
            if depth >= self.endpoint.limits.depth {
                return Err(MappingError::Limit("field path depth"));
            }
        }
        // Flattened SDK keys must not bypass constraints on virtual parents.
        self.budget.charge(self.ancestor_constraints.len())?;
        for &index in self.ancestor_constraints {
            let container = &rules[index];
            let Some((child, prefix)) = container.ancestor_child(path, &mut self.budget)? else {
                continue;
            };
            let mut shadowed = false;
            for earlier in &rules[..index] {
                if earlier.matches(&prefix, &mut self.budget)? {
                    shadowed = true;
                    break;
                }
            }
            if shadowed {
                continue;
            }
            if let Some(keys) = &container.rule.allowed_keys
                && !allowed_child(keys, child, &mut self.budget)?
            {
                return Err(MappingError::Rejected(
                    "unlisted flattened child key".into(),
                ));
            }
            suppress_unmapped |= container.rule.drops_unmapped_descendants();
        }
        Ok(suppress_unmapped)
    }

    fn find_matching_rule<'a>(
        &mut self,
        path: &[String],
        rules: &'a [CompiledRule],
    ) -> Result<Option<&'a CompiledRule>, MappingError> {
        for rule in rules {
            if rule.matches(path, &mut self.budget)? {
                return Ok(Some(rule));
            }
        }
        Ok(None)
    }

    fn validate_field(
        &mut self,
        value: &Value,
        rule: &FieldRule,
    ) -> Result<Option<Value>, MappingError> {
        if let Some(keys) = &rule.allowed_keys {
            // Configuration validation cannot know this event's runtime type.
            let object = value
                .as_object()
                .ok_or_else(|| MappingError::Rejected("allowed_keys requires an object".into()))?;
            for key in object.keys() {
                if !allowed_child(keys, key, &mut self.budget)? {
                    return Err(MappingError::Rejected(format!("unlisted child key {key}")));
                }
            }
        }
        // Truncation must not change an identifier, including before an
        // additional target's transform gets to inspect the source.
        if rule
            .validate
            .as_ref()
            .and_then(|v| v.max_length)
            .is_some_and(|max| value.as_str().is_some_and(|raw| raw.len() > max))
        {
            self.budget.charge(rule.also.len() + 1)?;
            if rule
                .target
                .iter()
                .chain(rule.also.iter().map(|also| &also.target))
                .any(|target| matches!(target, MappingTarget::TraceId | MappingTarget::SpanId))
            {
                return Err(MappingError::Rejected(
                    "identifier field length limit".into(),
                ));
            }
        }
        validate_and_coerce(value, rule.validate.as_ref(), &mut self.budget)
    }

    fn apply_rule_targets(
        &mut self,
        compiled: &CompiledRule,
        value: &Value,
        path: &[String],
    ) -> Result<(), MappingError> {
        let rule = &compiled.rule;
        if let Some(target) = &rule.target {
            self.write_target(target, value, path, Some(compiled))?;
        }
        for also in &rule.also {
            let transformed = match &also.transform {
                Some(transform) => Cow::Owned(
                    transform_value(transform, value, self.remaining, &mut self.budget)?
                        .ok_or_else(|| {
                            MappingError::Rejected(format!(
                                "transform cannot be applied at {}",
                                path.join(".")
                            ))
                        })?,
                ),
                None => Cow::Borrowed(value),
            };
            self.write_target(&also.target, &transformed, path, Some(compiled))?;
        }
        Ok(())
    }

    /// Clone the original event value before defaults, coercion, truncation or remapping.
    /// Return None when size tracking is disabled or the source path does not exist,
    /// as with a newly injected default.
    fn clone_source_for_size_tracking(
        &mut self,
        path: &[String],
    ) -> Result<Option<Value>, MappingError> {
        if !self.endpoint.config.filtered_item_size {
            return Ok(None);
        }
        let Some(value) = source_value_at_path(self.event, path, &mut self.budget)? else {
            return Ok(None);
        };
        self.budget
            .charge(json_size(value, self.budget.remaining())?)?;
        Ok(Some(value.clone()))
    }

    fn map_object_fields(
        &mut self,
        map: &Map<String, Value>,
        path: &mut Vec<String>,
        rules: &[CompiledRule],
        suppress_unmapped: bool,
    ) -> Result<(Option<Value>, Option<Value>), MappingError> {
        let mut body = Map::new();
        let mut retained = Map::new();
        let mut entries: Vec<_> = map.iter().collect();
        entries.sort_by_key(|(key, _)| *key);
        for (key, value) in entries {
            path.push(key.clone());
            let (child_body, child_retained) =
                self.map_value(value, path, rules, suppress_unmapped)?;
            _ = path.pop();
            if !suppress_unmapped && let Some(value) = child_body {
                self.reserve_output_bytes(json_size(key, self.remaining)? + 3)?;
                _ = body.insert(key.clone(), value);
            }
            if let Some(value) = child_retained {
                _ = retained.insert(key.clone(), value);
            }
        }
        if path.is_empty() && self.endpoint.config.filtered_item_size {
            let size = json_size(&retained, self.budget.remaining())?;
            self.budget.charge(size)?;
            self.write_attribute(false, "filtered_item_size", &Value::from(size))?;
        }
        // Defaults can add children without changing the original empty source object.
        if !path.is_empty() && !suppress_unmapped {
            let preserve_empty_source = map.is_empty()
                || (self.endpoint.config.unmapped.mode == UnmappedMode::Body
                    && retained.is_empty()
                    && (body.is_empty() || self.endpoint.config.filtered_item_size)
                    && source_value_at_path(self.event, path, &mut self.budget)?
                        .and_then(Value::as_object)
                        .is_some_and(Map::is_empty));
            if preserve_empty_source {
                if body.is_empty() {
                    return self.handle_unmapped_value(&Value::Object(Map::new()), path);
                }
                return Ok((
                    Some(Value::Object(body)),
                    self.clone_source_for_size_tracking(path)?,
                ));
            }
        }
        Ok((
            (!body.is_empty()).then_some(Value::Object(body)),
            (!retained.is_empty()).then_some(Value::Object(retained)),
        ))
    }

    fn handle_unmapped_value(
        &mut self,
        value: &Value,
        path: &[String],
    ) -> Result<(Option<Value>, Option<Value>), MappingError> {
        match self.endpoint.config.unmapped.mode {
            UnmappedMode::Body => {
                self.reserve_output_bytes(json_size(value, self.remaining)?)?;
                Ok((
                    Some(value.clone()),
                    self.clone_source_for_size_tracking(path)?,
                ))
            }
            UnmappedMode::Attribute => {
                if self.unmapped.len() >= self.endpoint.limits.attributes {
                    return Err(MappingError::Limit("unmapped paths"));
                }
                let path = path.join(".");
                self.reserve_output_bytes(json_size(&path, self.remaining)? + 1)?;
                self.unmapped.push(Value::String(path));
                Ok((None, None))
            }
            UnmappedMode::Drop => Ok((None, None)),
        }
    }

    fn build_attribute_key(
        &mut self,
        key: Option<&str>,
        prefix: Option<&str>,
        path: &[String],
        rule: Option<&CompiledRule>,
    ) -> Result<String, MappingError> {
        let source;
        let destination = if let Some(key) = key {
            key
        } else {
            self.budget
                .charge(path.iter().map(|key| key.len() + 1).sum())?;
            let start = rule
                .and_then(|rule| rule.path.iter().position(|part| part == "*"))
                .unwrap_or(0);
            source = path
                .iter()
                .flat_map(|key| key.split('.'))
                .skip(start)
                .collect::<Vec<_>>()
                .join(".");
            &source
        };
        let key = format!("{}{destination}", prefix.unwrap_or(""));
        if key.is_empty() {
            return Err(MappingError::Rejected(
                "attribute key must not be empty".into(),
            ));
        }
        Ok(key)
    }

    fn write_target(
        &mut self,
        target: &MappingTarget,
        value: &Value,
        path: &[String],
        rule: Option<&CompiledRule>,
    ) -> Result<(), MappingError> {
        self.budget.charge(1)?;
        match target {
            MappingTarget::Drop => {}
            MappingTarget::Attribute { key, prefix } | MappingTarget::Resource { key, prefix } => {
                let key =
                    self.build_attribute_key(key.as_deref(), prefix.as_deref(), path, rule)?;
                let encoded;
                let value = if value.is_object() || value.is_array() {
                    let size = json_size(value, self.remaining)?;
                    self.budget.charge(size)?;
                    encoded = Value::String(value.to_string());
                    &encoded
                } else {
                    value
                };
                self.write_attribute(
                    matches!(target, MappingTarget::Resource { .. }),
                    &key,
                    value,
                )?;
            }
            MappingTarget::EventName { .. } => {
                let name = event_name(
                    target,
                    value,
                    self.event,
                    &mut self.budget,
                    self.endpoint.limits,
                )?;
                self.reserve_output_bytes(json_size(&name, self.remaining)?)?;
                self.output.event_name = Some(name);
            }
            MappingTarget::Timestamp | MappingTarget::ObservedTimestamp => {
                if let Some(raw) = value.as_str() {
                    self.budget.charge(raw.len())?;
                }
                self.reserve_output_bytes(20)?;
                let time = parse_timestamp_nanos(value)?;
                if matches!(target, MappingTarget::Timestamp) {
                    self.output.time_unix_nano = Some(time);
                } else {
                    self.output.observed_time_unix_nano = Some(time);
                }
            }
            MappingTarget::TraceId => {
                if let Some(id) = hex_id(value)? {
                    self.reserve_output_bytes(65)?;
                    self.output.trace_id = Some(id);
                }
            }
            MappingTarget::SpanId => {
                if let Some(id) = hex_id(value)? {
                    self.reserve_output_bytes(33)?;
                    self.output.span_id = Some(id);
                }
            }
            MappingTarget::TraceFlags => {
                if let Some(raw) = value.as_str() {
                    self.budget.charge(raw.len())?;
                }
                self.reserve_output_bytes(10)?;
                let flags = value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| MappingError::Rejected("invalid trace flags".into()))?;
                self.output.flags = Some(flags);
            }
            MappingTarget::Severity { map } => {
                if let Some(raw) = value.as_str() {
                    self.budget.charge(raw.len().saturating_mul(2))?;
                }
                let key = string_value(value)
                    .ok_or_else(|| MappingError::Rejected("severity requires a scalar".into()))?;
                let (number, text) = map
                    .get(&key)
                    .map_or((0, "UNSPECIFIED"), |e| (e.number, e.text.as_str()));
                let bytes = json_size(&number, self.remaining)? + json_size(&text, self.remaining)?;
                self.reserve_output_bytes(bytes)?;
                self.output.severity_number = Some(number);
                self.output.severity_text = Some(text.to_owned());
            }
            MappingTarget::Scope { field, split } => {
                let raw = value
                    .as_str()
                    .ok_or_else(|| MappingError::Rejected("scope requires a string".into()))?;
                self.reserve_output_bytes(json_size(&raw, self.remaining)?)?;
                match field {
                    ScopeField::Name => self.output.scope_name = Some(raw.to_owned()),
                    ScopeField::Version => self.output.scope_version = Some(raw.to_owned()),
                    ScopeField::NameVersion => {
                        // Splitting adds a second pair of JSON quotes, even for an empty version.
                        self.reserve_output_bytes(2)?;
                        let (name, version) = match split {
                            Some(ScopeSplit::LastChar(separator)) => {
                                raw.rsplit_once(separator.as_str()).unwrap_or((raw, ""))
                            }
                            Some(ScopeSplit::DashSemver) => split_dash_semver(raw),
                            None => split_dash_semver(raw),
                        };
                        self.output.scope_name = Some(name.to_owned());
                        self.output.scope_version = Some(version.to_owned());
                    }
                }
            }
        }
        Ok(())
    }
}

/// Parse RFC 3339 into unsigned OTLP nanoseconds, rejecting negative or overflowing times.
fn parse_timestamp_nanos(value: &Value) -> Result<u64, MappingError> {
    value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .and_then(|t| {
            u64::try_from(t.timestamp())
                .ok()?
                .checked_mul(1_000_000_000)?
                .checked_add(u64::from(t.timestamp_subsec_nanos()))
        })
        .ok_or_else(|| MappingError::Rejected("invalid or out-of-range RFC 3339 timestamp".into()))
}

pub(super) fn allowed_child(
    keys: &[String],
    key: &str,
    budget: &mut Budget,
) -> Result<bool, MappingError> {
    budget.charge(key.len() + 1)?;
    let head = key.split('.').next();
    for allowed in keys {
        budget.charge(allowed.len().saturating_mul(2).saturating_add(1))?;
        if allowed == key || Some(allowed.as_str()) == head {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Validate a field, applying configured coercion and UTF-8-safe truncation.
/// Return an owned value on success, None for a skipped type failure, or an explicit
/// rejection/limit error. Existing numeric values retain their original precision.
fn validate_and_coerce(
    value: &Value,
    validation: Option<&Validation>,
    budget: &mut Budget,
) -> Result<Option<Value>, MappingError> {
    let Some(validation) = validation else {
        budget.charge(json_size(value, budget.remaining())?)?;
        return Ok(Some(value.clone()));
    };
    let failure = || match validation.on_validation_failure {
        ValidationFailure::Skip => Ok(None),
        ValidationFailure::Reject => Err(MappingError::Rejected("field type validation".into())),
    };
    let converted = match validation.expected_type {
        Some(ExpectedType::String) if !value.is_string() => return failure(),
        Some(ExpectedType::Integer) => match value
            .as_i64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        {
            Some(n) => Value::from(n),
            None => return failure(),
        },
        Some(ExpectedType::Float) if value.is_number() => value.clone(),
        Some(ExpectedType::Float) => match value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            .and_then(serde_json::Number::from_f64)
        {
            Some(n) => Value::Number(n),
            None => return failure(),
        },
        Some(ExpectedType::Boolean) if !value.is_boolean() => return failure(),
        Some(ExpectedType::StringCoerce) if !value.is_string() => {
            let size = json_size(value, budget.remaining())?;
            budget.charge(size)?;
            Value::String(value.to_string())
        }
        _ => {
            budget.charge(json_size(value, budget.remaining())?)?;
            value.clone()
        }
    };
    if let (Some(max), Value::String(s)) = (validation.max_length, &converted)
        && s.len() > max
    {
        return match validation.on_length_exceeded {
            LengthExceeded::Reject => Err(MappingError::Rejected("field length limit".into())),
            LengthExceeded::Truncate => {
                let mut end = max;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                Ok(Some(Value::String(s[..end].to_owned())))
            }
        };
    }
    Ok(Some(converted))
}

/// Render strings without JSON quotes, and numbers/booleans as their scalar text.
/// Null, arrays and objects have no supported string value here.
fn string_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn transform_value(
    transform: &ValueTransform,
    value: &Value,
    limit: usize,
    budget: &mut Budget,
) -> Result<Option<Value>, MappingError> {
    budget.charge(json_size(value, budget.remaining())?)?;
    if let ValueTransform::Format { template } = transform {
        budget.charge(template.len().saturating_mul(2))?;
        let Some(raw) = string_value(value) else {
            return Ok(None);
        };
        let count = template.matches("{value}").count();
        let size = (template.len() - count * "{value}".len())
            .checked_add(
                count
                    .checked_mul(raw.len())
                    .ok_or(MappingError::Limit("transform bytes"))?,
            )
            .ok_or(MappingError::Limit("transform bytes"))?;
        if size > limit {
            return Err(MappingError::Limit("transform bytes"));
        }
        budget.charge(size)?;
    }
    if let ValueTransform::SplitTake { delimiter, .. } = transform {
        let Some(raw) = value.as_str() else {
            return Ok(None);
        };
        budget.charge(raw.len().saturating_mul(2).saturating_add(delimiter.len()))?;
        return Ok(transform.apply(value));
    }
    Ok(transform.apply(value))
}

fn event_name(
    target: &MappingTarget,
    value: &Value,
    event: &Value,
    budget: &mut Budget,
    limits: Limits,
) -> Result<String, MappingError> {
    let MappingTarget::EventName {
        prefix,
        split_last,
        strip_segment,
    } = target
    else {
        return Err(MappingError::Config("event-name selector target".into()));
    };
    let raw = value
        .as_str()
        .ok_or_else(|| MappingError::Rejected("event name requires a string".into()))?;
    budget.charge(raw.len())?;
    let mut name = raw.to_owned();
    if let Some(strip) = strip_segment {
        let match_path = if let Some(path) = strip.match_field() {
            validate_match_field(path, limits, budget)?;
            Some(path.split('.').map(str::to_owned).collect::<Vec<_>>())
        } else {
            None
        };
        let field = match &match_path {
            Some(path) => resolve(event, path, budget)?.and_then(Value::as_str),
            None => None,
        };
        let mut offset = 0;
        for (index, segment) in raw.split('.').enumerate() {
            if index == strip.index() {
                let end = offset + segment.len();
                if strip.matches_segment(segment, field) {
                    name = if end < raw.len() {
                        format!("{}{}", &raw[..offset], &raw[end + 1..])
                    } else {
                        raw[..offset.saturating_sub(1)].to_owned()
                    };
                }
                break;
            }
            offset += segment.len() + 1;
        }
    }
    if let Some(separator) = split_last
        && let Some((_, tail)) = name.rsplit_once(separator.as_str())
    {
        name = tail.to_owned();
    }
    let prefix = prefix.as_deref().unwrap_or("");
    if prefix.len().saturating_add(name.len()) > limits.output_bytes {
        return Err(MappingError::Limit("event-name bytes"));
    }
    Ok(format!("{prefix}{name}"))
}

fn validate_name(name: &str, validation: &EventNameValidation) -> Result<(), MappingError> {
    let valid = match validation {
        EventNameValidation::None => true,
        EventNameValidation::PrintableAscii => {
            !name.is_empty() && name.bytes().all(|b| (b'!'..=b'~').contains(&b))
        }
        EventNameValidation::OtelSemconv => {
            name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
                && name
                    .bytes()
                    .last()
                    .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_')
                && !name
                    .as_bytes()
                    .windows(2)
                    .any(|p| b"._".contains(&p[0]) && b"._".contains(&p[1]))
        }
    };
    if valid {
        Ok(())
    } else {
        Err(MappingError::Rejected("invalid final event name".into()))
    }
}

fn hex_id<const N: usize>(value: &Value) -> Result<Option<[u8; N]>, MappingError> {
    let raw = value
        .as_str()
        .ok_or_else(|| MappingError::Rejected("identifier requires a string".into()))?;
    if raw.len() != N * 2 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MappingError::Rejected(
            "invalid hexadecimal identifier".into(),
        ));
    }
    let mut id = [0; N];
    for (byte, pair) in id.iter_mut().zip(raw.as_bytes().as_chunks::<2>().0) {
        let hex = |b: u8| {
            if b.is_ascii_digit() {
                b - b'0'
            } else {
                b.to_ascii_lowercase() - b'a' + 10
            }
        };
        *byte = hex(pair[0]) * 16 + hex(pair[1]);
    }
    Ok(id.iter().any(|byte| *byte != 0).then_some(id))
}

/// Look up original source keys without reinterpreting their dots as path separators.
fn source_value_at_path<'a>(
    source: &'a Value,
    path: &[String],
    budget: &mut Budget,
) -> Result<Option<&'a Value>, MappingError> {
    let mut value = source;
    for key in path {
        budget.charge(key.len() + 1)?;
        let Some(child) = value.get(key) else {
            return Ok(None);
        };
        value = child;
    }
    Ok(Some(value))
}

/// Prefer the longest complete dotted-key match, falling back from dead ends.
/// Charge every attempted lookup, including backtracking, before allocating keys.
fn resolve<'a>(
    value: &'a Value,
    path: &[String],
    budget: &mut Budget,
) -> Result<Option<&'a Value>, MappingError> {
    budget.charge(1)?;
    if path.is_empty() {
        return Ok(Some(value));
    }
    for length in (1..=path.len()).rev() {
        budget.charge(path[..length].iter().map(|part| part.len() + 1).sum())?;
        if let Some(child) = value.get(path[..length].join("."))
            && let Some(found) = resolve(child, &path[length..], budget)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Insert beneath the longest viable dotted parent, backtracking from dead ends.
/// Structural failure returns `false` without mutation; resource errors never backtrack.
fn insert_default(
    value: &mut Value,
    path: &[String],
    default: &Value,
    limits: Limits,
    budget: &mut Budget,
    nodes: &mut usize,
    depth: usize,
) -> Result<bool, MappingError> {
    if path.is_empty() {
        return Err(MappingError::Config("empty default path".into()));
    }
    budget.charge(1)?;
    let Some(map) = value.as_object_mut() else {
        return Ok(false);
    };
    if path.len() == 1 {
        budget.charge(path[0].len() + 1)?;
        let added = inspect_json(
            default,
            Limits {
                nodes: limits.nodes.saturating_sub(*nodes),
                depth: limits.depth.saturating_sub(depth),
                ..limits
            },
            budget,
        )?;
        *nodes += added;
        _ = map.insert(path[0].clone(), default.clone());
        return Ok(true);
    }
    for length in (1..path.len()).rev() {
        budget.charge(path[..length].iter().map(|part| part.len() + 1).sum())?;
        let key = path[..length].join(".");
        let child = match map.entry(key) {
            serde_json::map::Entry::Occupied(entry) => entry.into_mut(),
            serde_json::map::Entry::Vacant(entry) => {
                if length > 1 {
                    continue;
                }
                if depth >= limits.depth {
                    return Err(MappingError::Limit("nesting depth"));
                }
                if *nodes >= limits.nodes {
                    return Err(MappingError::Limit("value nodes"));
                }
                budget.charge(1)?;
                *nodes += 1;
                entry.insert(Value::Object(Map::new()))
            }
        };
        if insert_default(
            child,
            &path[length..],
            default,
            limits,
            budget,
            nodes,
            depth + 1,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Scenario: event-name lookup receives a match path deeper than its processing limit.
    /// Guarantees: lookup rejects excessive path depth even when the source event is empty.
    #[test]
    fn strip_match_field_runtime_depth_is_enforced() {
        let target = serde_json::from_value(json!({
            "kind": "event_name",
            "strip_segment": {"index": 1, "match_field": "a.b.c"}
        }))
        .expect("target");
        assert_eq!(
            event_name(
                &target,
                &json!("Event.key"),
                &json!({}),
                &mut Budget::new(Limits::default().work),
                Limits {
                    depth: 2,
                    ..Limits::default()
                },
            ),
            Err(MappingError::Limit("rule depth"))
        );
    }

    /// Scenario: an absent match field fits the lookup budget but leaves no allowance to materialize its path.
    /// Guarantees: path preparation consumes work in addition to lookup, while sufficient allowance preserves the name.
    #[test]
    fn strip_match_field_materialization_consumes_work() {
        let path = "k".repeat(1024);
        let target = serde_json::from_value(json!({
            "kind": "event_name",
            "strip_segment": {"index": 1, "match_field": path}
        }))
        .expect("target");
        let event = json!({});
        let value = json!("Event.key");
        let mut budget = Budget::new(Limits::default().work);
        assert_eq!(
            resolve(&event, std::slice::from_ref(&path), &mut budget).expect("lookup"),
            None
        );
        let lookup_work = Limits::default().work - budget.remaining();
        assert_eq!(
            event_name(
                &target,
                &value,
                &event,
                &mut Budget::new("Event.key".len() + lookup_work),
                Limits::default(),
            ),
            Err(MappingError::Limit("traversal work"))
        );
        assert_eq!(
            event_name(
                &target,
                &value,
                &event,
                &mut Budget::new(Limits::default().work),
                Limits::default(),
            ),
            Ok("Event.key".into())
        );
    }

    /// Scenario: a scalar dotted parent adds a failed probe before the same nested default insertion path.
    /// Guarantees: failed parent probes consume work instead of permitting unmetered backtracking.
    #[test]
    fn default_insertion_backtracking_consumes_work() {
        let limits = Limits::default();
        let path = vec!["a".into(), "b".into(), "c".into()];
        let mut direct = json!({"a": {"b": {}}});
        let mut nodes =
            inspect_json(&direct, limits, &mut Budget::new(limits.work)).expect("direct nodes");
        let mut budget = Budget::new(1024);
        _ = insert_default(
            &mut direct,
            &path,
            &json!(1),
            limits,
            &mut budget,
            &mut nodes,
            1,
        )
        .expect("direct insertion");
        let direct_work = 1024 - budget.remaining();
        let mut fallback = json!({"a.b": false, "a": {"b": {}}});
        let mut nodes =
            inspect_json(&fallback, limits, &mut Budget::new(limits.work)).expect("fallback nodes");
        assert_eq!(
            insert_default(
                &mut fallback,
                &path,
                &json!(1),
                limits,
                &mut Budget::new(direct_work),
                &mut nodes,
                1,
            ),
            Err(MappingError::Limit("traversal work"))
        );
    }

    /// Scenario: a longer dotted prefix succeeds or is a dead end before a shorter prefix resolves.
    /// Guarantees: complete dotted matches win and fallback lookups consume additional bounded traversal work.
    #[test]
    fn complete_path_lookup_precedence_and_work() {
        let path = vec!["a".into(), "b".into(), "c".into()];
        let direct = json!({"a.b": {"c": 1}, "a": {"b": {"c": 2}}});
        let fallback = json!({"a.b": {"other": 1}, "a": {"b": {"c": 2}}});
        let mut budget = Budget::new(1024);
        assert_eq!(
            resolve(&direct, &path, &mut budget).expect("direct lookup"),
            Some(&json!(1))
        );
        let direct_work = 1024 - budget.remaining();
        assert_eq!(
            resolve(&fallback, &path, &mut Budget::new(direct_work)),
            Err(MappingError::Limit("traversal work"))
        );
        assert_eq!(
            resolve(&fallback, &path, &mut Budget::new(1024)).expect("fallback"),
            Some(&json!(2))
        );
    }
}
