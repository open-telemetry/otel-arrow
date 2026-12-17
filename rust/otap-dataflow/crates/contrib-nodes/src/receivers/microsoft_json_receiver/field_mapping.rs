// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Endpoint semantic compilation and boundary-preserving field-path matching.
//!
//! Route-set loading belongs to `startup`; filesystem helpers live in `config_files`.

#![allow(dead_code)] // The receiver remains non-operational until the runtime phase.

use super::config::{
    EndpointConfig, EventAction, FieldRule, MappingTarget, OnMissing, ScopeField, ScopeSplit,
    ValueTransform,
};
use super::data_limits::{Budget, Limits, inspect_json};
use super::error::MappingError;
use super::ikey_filter::{self, IkeyValidator};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

// Conservative work units per DP state, in addition to compared string bytes:
// state resets, transition checks, result writes and boundary merging.
const SELECTOR_STATE_WORK: usize = 4;

#[derive(Debug, Clone)]
pub(crate) struct CompiledRule {
    pub path: Vec<String>,
    pub rule: FieldRule,
    allocation_work: usize,
}

impl CompiledRule {
    /// Find the immediate child below a matching actual or virtual ancestor.
    ///
    /// Returns the child key and the matched parent prefix, preserving actual
    /// object-key boundaries for precedence checks. For `groups.*.parent`,
    /// `["groups", "foo.bar", "parent.bad"]` yields `bad` below
    /// `["groups", "foo.bar", "parent"]`. A matching field itself is not a child.
    pub fn ancestor_child<'a>(
        &self,
        path: &'a [String],
        budget: &mut Budget,
    ) -> Result<Option<(&'a str, Vec<String>)>, MappingError> {
        budget.charge(path.iter().map(|key| key.len() + 1).sum::<usize>() + 1)?;
        let root_mismatch = self.path.first().is_some_and(|first| {
            first != "*"
                && path.first().and_then(|key| key.split('.').next()) != Some(first.as_str())
        });
        if root_mismatch {
            return Ok(None);
        }
        let source_segments = path.iter().map(|key| key.split('.').count()).sum::<usize>();
        if source_segments <= self.path.len() || self.matches(path, budget)? {
            return Ok(None);
        }
        let mut preceding_parts = 0;
        for (index, key) in path.iter().enumerate() {
            budget.charge(key.len() + 1)?;
            // Prefer a whole literal key before interpreting its dots as
            // virtual boundaries, just as the matcher does for wildcards.
            for end in std::iter::once(key.len()).chain(
                key.char_indices()
                    .rev()
                    .filter_map(|(offset, ch)| (ch == '.').then_some(offset)),
            ) {
                budget.charge(end + 1)?;
                if preceding_parts + key[..end].split('.').count() < self.path.len() {
                    continue;
                }
                let child = if end == key.len() {
                    path.get(index + 1).map(String::as_str)
                } else {
                    Some(&key[end + 1..])
                };
                let Some(child) = child else { continue };
                budget
                    .charge(path[..index].iter().map(|s| s.len() + 1).sum::<usize>() + end + 1)?;
                let mut prefix = path[..index].to_vec();
                prefix.push(key[..end].to_owned());
                if self.matches(&prefix, budget)? {
                    return Ok(Some((child, prefix)));
                }
            }
            preceding_parts += key.split('.').count();
        }
        Ok(None)
    }

    /// Match a complete source path whose entries are actual object keys.
    ///
    /// Exact segments may cross dotted-key boundaries; a wildcard can consume
    /// multiple dotted segments within one actual key, but not across actual keys.
    /// Thus `tags.*` matches
    /// `["tags", "ai.user.id"]`, without matching two separate nested keys.
    /// `current[i]` tracks matched pattern prefixes; `boundary` keeps wildcard
    /// continuations available at each virtual suffix within the current actual key.
    /// Work is charged before DP allocation.
    pub fn matches(&self, path: &[String], budget: &mut Budget) -> Result<bool, MappingError> {
        let pattern_bytes = self.path.iter().map(String::len).sum::<usize>();
        budget.charge(pattern_bytes + path.iter().map(String::len).sum::<usize>() + 1)?;
        let parts = path.iter().map(|key| key.split('.').count()).sum::<usize>();
        // Account for every DP row, string comparison and boundary pass before
        // allocating scratch buffers or entering the multiplicative loop.
        let row_work = pattern_bytes.saturating_add(SELECTOR_STATE_WORK * (self.path.len() + 1));
        budget
            .charge(row_work.saturating_mul(parts.saturating_add(path.len()).saturating_add(1)))?;
        let mut current = vec![false; self.path.len() + 1];
        let mut next = current.clone();
        let mut boundary = current.clone();
        current[0] = true;
        for key in path {
            boundary.fill(false);
            for part in key.split('.') {
                next.fill(false);
                for (index, expected) in self.path.iter().enumerate() {
                    if current[index] {
                        if expected == "*" {
                            // Keep consuming dotted segments within this actual key.
                            boundary[index + 1] = true;
                            next[index + 1] = true;
                        } else if expected == part {
                            next[index + 1] = true;
                        }
                    }
                }
                std::mem::swap(&mut current, &mut next);
                for (matched, end) in current.iter_mut().zip(&boundary) {
                    *matched |= end;
                }
            }
        }
        Ok(current[self.path.len()])
    }
}

#[derive(Debug)]
pub(crate) struct CompiledOverride {
    pub pattern: String,
    pub action: EventAction,
    pub rules: Vec<CompiledRule>,
    pub ancestor_constraints: Vec<usize>,
}

#[derive(Debug)]
pub(crate) struct CompiledEndpoint {
    pub config: EndpointConfig,
    pub rules: Vec<CompiledRule>,
    pub ancestor_constraints: Vec<usize>,
    pub overrides: Vec<CompiledOverride>,
    pub ikey_validator: Option<IkeyValidator>,
    pub env_resource_attrs: BTreeMap<String, serde_json::Value>,
    pub event_pattern_work: usize,
    pub limits: Limits,
}

impl CompiledEndpoint {
    /// Compile one endpoint's base/override rules, policies and protocol settings.
    /// The environment resolver is injected so tests never mutate process state.
    /// External iKey filter files are loaded synchronously when configured.
    pub fn compile(
        config: &EndpointConfig,
        config_dir: Option<&Path>,
        environment: &impl Fn(&str) -> Result<String, std::env::VarError>,
    ) -> Result<Self, MappingError> {
        Self::with_limits(config, config_dir, environment, Limits::default())
    }

    pub fn with_limits(
        config: &EndpointConfig,
        config_dir: Option<&Path>,
        environment: &impl Fn(&str) -> Result<String, std::env::VarError>,
        limits: Limits,
    ) -> Result<Self, MappingError> {
        limits.validate()?;
        if config.body_format.0.is_empty()
            || config.max_request_body_size == Some(0)
            || config.max_event_size == Some(0)
            || config.unmapped.attribute_key.is_empty()
        {
            return Err(MappingError::Config(
                "empty body formats, attribute key or zero byte limit".into(),
            ));
        }
        let mut budget = Budget::new(limits.work);
        let rules = compile_field_rules(&config.rules, limits, &mut budget)?;
        validate_event_name_rules(&rules, &mut budget)?;
        validate_container_rules(&rules, &mut budget)?;
        let mut overrides = Vec::new();
        let mut count = rules.len();
        let mut entries: Vec<_> = config.event_overrides.iter().collect();
        entries.sort_by_key(|(pattern, _)| *pattern);
        for (pattern, entry) in entries {
            validate_pattern(pattern)?;
            budget.charge(pattern.len())?;
            let additions = compile_field_rules(&entry.rules, limits, &mut budget)?;
            if entry.inherit_rules && count.saturating_add(rules.len()) > limits.rules {
                return Err(MappingError::Limit("compiled rules"));
            }
            if entry.inherit_rules {
                for rule in &rules {
                    budget.charge(rule.allocation_work)?;
                }
            }
            let mut merged = if entry.inherit_rules {
                rules.clone()
            } else {
                Vec::new()
            };
            // Only the first local declaration can overlay an inherited path.
            budget.charge(merged.len())?;
            let mut overlaid = vec![false; merged.len()];
            for addition in additions {
                let addition_bytes = addition.path.iter().map(String::len).sum::<usize>();
                let mut matching = None;
                for (index, candidate) in merged.iter().take(overlaid.len()).enumerate() {
                    budget.charge(
                        addition_bytes
                            + addition.path.len()
                            + candidate.path.iter().map(String::len).sum::<usize>()
                            + candidate.path.len()
                            + 1,
                    )?;
                    if candidate.path == addition.path {
                        if !overlaid[index] {
                            matching = Some(index);
                        }
                        break;
                    }
                }
                if let Some(index) = matching {
                    overlaid[index] = true;
                    let existing = &mut merged[index];
                    if addition.rule.target.is_some() {
                        let required = addition
                            .rule
                            .required
                            .clone()
                            .or(existing.rule.required.clone());
                        *existing = addition;
                        existing.rule.required = required;
                    } else {
                        let overlay = addition.rule;
                        if overlay.required.is_some() {
                            existing.rule.required = overlay.required;
                        }
                        if overlay.allowed_keys.is_some() {
                            existing.rule.allowed_keys = overlay.allowed_keys;
                        }
                        if overlay.validate.is_some() {
                            existing.rule.validate = overlay.validate;
                        }
                        if !overlay.also.is_empty() {
                            existing.rule.also = overlay.also;
                        }
                    }
                } else {
                    if count.saturating_add(merged.len()) >= limits.rules {
                        return Err(MappingError::Limit("compiled rules"));
                    }
                    merged.push(addition);
                }
            }
            count = count
                .checked_add(merged.len())
                .ok_or(MappingError::Limit("compiled rules"))?;
            if count > limits.rules {
                return Err(MappingError::Limit("compiled rules"));
            }
            validate_event_name_rules(&merged, &mut budget)?;
            validate_container_rules(&merged, &mut budget)?;
            let ancestor_constraints = compile_ancestor_constraint_indices(&merged, &mut budget)?;
            overrides.push(CompiledOverride {
                pattern: pattern.clone(),
                action: entry.action.clone(),
                rules: merged,
                ancestor_constraints,
            });
        }
        // Exact overrides precede globs; overlapping globs use the longest prefix.
        overrides.sort_by(|a, b| {
            a.pattern
                .ends_with('*')
                .cmp(&b.pattern.ends_with('*'))
                .then_with(|| b.pattern.len().cmp(&a.pattern.len()))
                .then_with(|| a.pattern.cmp(&b.pattern))
        });
        for pattern in &config.drop_events {
            validate_pattern(pattern)?;
        }
        let event_pattern_work = overrides
            .iter()
            .map(|entry| entry.pattern.as_str())
            .chain(config.drop_events.iter().map(String::as_str))
            .fold(0usize, |work, pattern| {
                work.saturating_add(pattern.len()).saturating_add(1)
            });
        for mapping in &config.header_mappings {
            if mapping.header.is_empty()
                || !mapping.header.bytes().all(is_http_token_byte)
                || !matches!(
                    mapping.target,
                    MappingTarget::Attribute { .. } | MappingTarget::Resource { .. }
                )
            {
                return Err(MappingError::Config(
                    "header mappings require a valid name and an attribute/resource target".into(),
                ));
            }
            validate_target(&mapping.target, limits, &mut budget)?;
        }
        let (ikey_validator, _) = match &config.ikey_filter {
            Some(source) => {
                ikey_filter::compile_source(source, config_dir).map_err(MappingError::Config)?
            }
            None => (None, None),
        };
        if let Some(validator) = &ikey_validator {
            budget.charge(validator.comparison_work())?;
        }
        let mut env_resource_attrs = BTreeMap::new();
        let mut environment_keys: Vec<_> = config.env_resource_attrs.iter().collect();
        environment_keys.sort();
        let mut destinations = HashSet::new();
        for (name, key) in environment_keys {
            if name.is_empty() || key.is_empty() || !destinations.insert(key) {
                return Err(MappingError::Config("environment mappings require unique non-empty attribute keys and variable names".into()));
            }
            match environment(name) {
                Ok(value) if !value.is_empty() => {
                    budget.charge(key.len() + value.len())?;
                    _ = env_resource_attrs.insert(key.clone(), value.into());
                }
                Ok(_) | Err(std::env::VarError::NotPresent) => {}
                Err(e) => {
                    return Err(MappingError::Config(format!(
                        "environment variable {name}: {e}"
                    )));
                }
            }
        }
        let mut config = config.clone();
        for mapping in &mut config.header_mappings {
            mapping.header.make_ascii_lowercase();
        }
        if config.allowed_methods.is_empty() {
            config.allowed_methods.push("POST".into());
        }
        for method in &mut config.allowed_methods {
            if method.is_empty() || !method.bytes().all(is_http_token_byte) {
                return Err(MappingError::Config("invalid HTTP method".into()));
            }
            method.make_ascii_uppercase();
        }
        for content_type in &mut config.accepted_content_types {
            *content_type = content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !content_type.split_once('/').is_some_and(|(kind, subtype)| {
                !kind.is_empty()
                    && !subtype.is_empty()
                    && kind.bytes().all(is_http_token_byte)
                    && subtype.bytes().all(is_http_token_byte)
            }) {
                return Err(MappingError::Config("invalid accepted content type".into()));
            }
        }
        config.cors.cache_control = config
            .cors
            .cache_control
            .replace("<max-age>", &config.cors.max_age_seconds.to_string());
        let mut query_headers = std::collections::HashMap::new();
        for (parameter, header) in config.query_string_headers {
            if parameter.is_empty() || header.is_empty() || !header.bytes().all(is_http_token_byte)
            {
                return Err(MappingError::Config(
                    "invalid query-string header promotion".into(),
                ));
            }
            if query_headers
                .insert(parameter.to_ascii_lowercase(), header.to_ascii_lowercase())
                .is_some()
            {
                return Err(MappingError::Config(
                    "duplicate case-insensitive query-string parameter".into(),
                ));
            }
        }
        config.query_string_headers = query_headers;
        let ancestor_constraints = compile_ancestor_constraint_indices(&rules, &mut budget)?;
        Ok(Self {
            config,
            rules,
            ancestor_constraints,
            overrides,
            ikey_validator,
            env_resource_attrs,
            event_pattern_work,
            limits,
        })
    }
}

/// Index rules whose allow-list or drop policy also constrains flattened children.
/// Preserve declaration order so the mapper can apply first-match precedence.
fn compile_ancestor_constraint_indices(
    rules: &[CompiledRule],
    budget: &mut Budget,
) -> Result<Vec<usize>, MappingError> {
    budget.charge(rules.len())?;
    Ok(rules
        .iter()
        .enumerate()
        .filter_map(|(index, rule)| rule.rule.constrains_descendants().then_some(index))
        .collect())
}

fn validate_event_name_rules(
    rules: &[CompiledRule],
    budget: &mut Budget,
) -> Result<(), MappingError> {
    let mut names = 0;
    for (index, rule) in rules.iter().enumerate() {
        if rule
            .rule
            .also
            .iter()
            .any(|also| also.target.is_event_name())
        {
            return Err(MappingError::Config(
                "event_name must be a primary target, not an additional target".into(),
            ));
        }
        if rule
            .rule
            .target
            .as_ref()
            .is_some_and(MappingTarget::is_event_name)
        {
            names += 1;
            if names > 1 || rule.path.iter().any(|segment| segment == "*") {
                return Err(MappingError::Config(
                    "each mapping requires at most one exact event_name target".into(),
                ));
            }
            for earlier in &rules[..index] {
                if selector_overlap(&earlier.path, &rule.path, budget)? {
                    return Err(MappingError::Config(
                        "event_name target must precede overlapping field rules".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_container_rules(
    rules: &[CompiledRule],
    budget: &mut Budget,
) -> Result<(), MappingError> {
    for (index, parent) in rules.iter().enumerate() {
        budget.charge(1)?;
        if !parent.rule.coerces_unmapped_value() {
            continue;
        }
        budget.charge(parent.path.iter().map(|part| part.len() + 1).sum())?;
        let mut descendants = parent.path.clone();
        descendants.push("*".into());
        for (child_index, child) in rules.iter().enumerate() {
            budget.charge(1)?;
            if child_index != index && selector_overlap(&descendants, &child.path, budget)? {
                return Err(MappingError::Config(format!(
                    "targetless string_coerce rule `{}` overlaps descendant rule `{}`",
                    parent.path.join("."),
                    child.path.join(".")
                )));
            }
        }
    }
    Ok(())
}

/// Check whether two configured selectors could match the same source field,
/// including a wildcard consuming several segments inside one literal dotted key.
fn selector_overlap(
    pattern: &[String],
    path: &[String],
    budget: &mut Budget,
) -> Result<bool, MappingError> {
    let bytes = pattern.iter().chain(path).map(String::len).sum::<usize>();
    budget.charge(
        bytes
            .saturating_add(SELECTOR_STATE_WORK)
            .saturating_mul(pattern.len() + 1)
            .saturating_mul(path.len() + 1),
    )?;
    let mut current = vec![false; path.len() + 1];
    let mut next = current.clone();
    current[0] = true;
    for expected in pattern {
        next.fill(false);
        for (index, part) in path.iter().enumerate() {
            // Either selector's wildcard can cover several literal dotted
            // segments. Each wildcard must consume at least one segment.
            next[index + 1] = match (expected.as_str(), part.as_str()) {
                ("*", "*") => current[index] || next[index] || current[index + 1],
                ("*", _) => current[index] || next[index],
                (_, "*") => current[index] || current[index + 1],
                _ => current[index] && expected == part,
            };
        }
        std::mem::swap(&mut current, &mut next);
    }
    Ok(current[path.len()])
}

/// RFC 9110 `tchar`, shared by header names, methods and media-type tokens.
fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

pub(crate) fn pattern_matches(pattern: &str, name: &str) -> bool {
    pattern
        .strip_suffix('*')
        .map_or(pattern == name, |prefix| name.starts_with(prefix))
}

fn validate_pattern(pattern: &str) -> Result<(), MappingError> {
    if pattern.is_empty() || pattern.strip_suffix('*').unwrap_or(pattern).contains('*') {
        return Err(MappingError::Config(format!(
            "invalid event pattern `{pattern}`"
        )));
    }
    Ok(())
}

/// Validate individual rule definitions and compile their nested paths in declaration order.
///
/// Produces absolute paths without child-rule trees and enforces compilation safeguards.
/// Grouping-only parents contribute path prefixes, not terminal matching rules.
/// Defaults, targets and transform settings are validated here; event-value transforms
/// are not executed. Cross-rule checks and override merging belong to endpoint compilation.
fn compile_field_rules(
    source: &[FieldRule],
    limits: Limits,
    budget: &mut Budget,
) -> Result<Vec<CompiledRule>, MappingError> {
    fn compile_nested_rules(
        source: &[FieldRule],
        prefix: &[String],
        result: &mut Vec<CompiledRule>,
        limits: Limits,
        budget: &mut Budget,
    ) -> Result<(), MappingError> {
        for rule in source {
            let grouping_only = rule.target.is_none()
                && rule.validate.is_none()
                && rule.allowed_keys.is_none()
                && rule.required.is_none()
                && rule.also.is_empty();
            if grouping_only && rule.children.as_ref().is_none_or(Vec::is_empty) {
                return Err(MappingError::Config(
                    "targetless leaf rules require validation or mapping metadata".into(),
                ));
            }
            let before = budget.remaining();
            budget.charge(rule.path.len() + 1)?;
            if result.len() >= limits.rules {
                return Err(MappingError::Limit("compiled rules"));
            }
            let mut path = prefix.to_vec();
            for part in rule.path.split('.') {
                if part.is_empty() || (part.contains('*') && part != "*") {
                    return Err(MappingError::Config(format!(
                        "invalid field path `{}`",
                        rule.path
                    )));
                }
                if path.len() >= limits.depth {
                    return Err(MappingError::Limit("rule depth"));
                }
                path.push(part.to_owned());
            }
            if path.len() > limits.depth {
                return Err(MappingError::Limit("rule depth"));
            }
            budget.charge(path.iter().map(String::len).sum::<usize>())?;
            if let Some(required) = &rule.required {
                if path.iter().any(|p| p == "*") {
                    return Err(MappingError::Config(
                        "required wildcard paths are ambiguous".into(),
                    ));
                }
                if matches!(required.on_missing, OnMissing::Default)
                    && required.default_value.is_none()
                {
                    return Err(MappingError::Config(
                        "required default action needs default_value".into(),
                    ));
                }
                if let Some(value) = &required.default_value {
                    _ = inspect_json(value, limits, budget)?;
                }
            }
            if let Some(target) = &rule.target {
                validate_target(target, limits, budget)?;
            }
            if let Some(keys) = &rule.allowed_keys {
                for key in keys {
                    budget.charge(key.len() + 1)?;
                }
            }
            budget.charge(rule.also.len())?;
            for also in &rule.also {
                validate_target(&also.target, limits, budget)?;
                if let Some(transform) = &also.transform {
                    match transform {
                        ValueTransform::SplitTake { delimiter, .. } if delimiter.is_empty() => {
                            return Err(MappingError::Config(
                                "split delimiter must not be empty".into(),
                            ));
                        }
                        ValueTransform::Format { template } => budget.charge(template.len())?,
                        ValueTransform::SplitTake { delimiter, .. } => {
                            budget.charge(delimiter.len())?
                        }
                        _ => {}
                    }
                }
            }
            if !grouping_only {
                let flat = FieldRule {
                    path: rule.path.clone(),
                    target: rule.target.clone(),
                    validate: rule.validate.clone(),
                    allowed_keys: rule.allowed_keys.clone(),
                    required: rule.required.clone(),
                    also: rule.also.clone(),
                    children: None,
                };
                result.push(CompiledRule {
                    path: path.clone(),
                    rule: flat,
                    allocation_work: before - budget.remaining(),
                });
            }
            if let Some(children) = &rule.children {
                compile_nested_rules(children, &path, result, limits, budget)?;
            }
        }
        Ok(())
    }
    let mut result = Vec::new();
    compile_nested_rules(source, &[], &mut result, limits, budget)?;
    Ok(result)
}

/// Charge and validate an exact match path before allocating its components.
pub(super) fn validate_match_field(
    path: &str,
    limits: Limits,
    budget: &mut Budget,
) -> Result<(), MappingError> {
    budget.charge(path.len().saturating_add(1))?;
    for (index, part) in path.split('.').enumerate() {
        if part.is_empty() || part.contains('*') {
            return Err(MappingError::Config(
                "strip_segment needs an exact match_field path".into(),
            ));
        }
        if index >= limits.depth {
            return Err(MappingError::Limit("rule depth"));
        }
    }
    Ok(())
}

fn validate_target(
    target: &MappingTarget,
    limits: Limits,
    budget: &mut Budget,
) -> Result<(), MappingError> {
    match target {
        MappingTarget::EventName {
            prefix,
            split_last,
            strip_segment,
        } => {
            if let Some(prefix) = prefix {
                budget.charge(prefix.len())?;
            }
            if split_last.as_deref() == Some("") {
                return Err(MappingError::Config(
                    "event-name split delimiter must not be empty".into(),
                ));
            }
            if let Some(separator) = split_last {
                budget.charge(separator.len())?;
            }
            if let Some(path) = strip_segment.as_ref().and_then(|strip| strip.match_field()) {
                validate_match_field(path, limits, budget)?;
            }
        }
        MappingTarget::Attribute { key, prefix } | MappingTarget::Resource { key, prefix } => {
            if key.as_deref() == Some("") {
                return Err(MappingError::Config(
                    "attribute key must not be empty".into(),
                ));
            }
            if let Some(key) = key {
                budget.charge(key.len())?;
            }
            if let Some(prefix) = prefix {
                budget.charge(prefix.len())?;
            }
        }
        MappingTarget::Scope {
            split: Some(_),
            field: ScopeField::Name | ScopeField::Version,
        } => {
            return Err(MappingError::Config(
                "scope split requires name_version".into(),
            ));
        }
        MappingTarget::Scope {
            split: Some(ScopeSplit::LastChar(delimiter)),
            ..
        } if delimiter.is_empty() => {
            return Err(MappingError::Config(
                "scope split delimiter must not be empty".into(),
            ));
        }
        MappingTarget::Scope {
            split: Some(ScopeSplit::LastChar(delimiter)),
            ..
        } => budget.charge(delimiter.len())?,
        MappingTarget::Severity { map } => {
            for (key, entry) in map {
                budget.charge(key.len() + entry.text.len() + 1)?;
                if !(0..=24).contains(&entry.number) {
                    return Err(MappingError::Config(
                        "severity numbers must be in 0..=24".into(),
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(())
}
