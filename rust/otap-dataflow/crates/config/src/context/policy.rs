// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Declarative context entry policies.

use crate::context::ContextEntryName;
use schemars::JsonSchema;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// User-defined composite context entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextPolicy {
    /// Named entries.
    #[serde(default, deserialize_with = "deserialize_context_entries")]
    pub entries: BTreeMap<ContextEntryName, ContextEntryDefinition>,
}

/// Collects declarations by name; as with any map, a later duplicate name replaces an earlier one.
impl FromIterator<ContextEntryDeclaration> for ContextPolicy {
    fn from_iter<T: IntoIterator<Item = ContextEntryDeclaration>>(iter: T) -> Self {
        Self {
            entries: iter
                .into_iter()
                .map(|declaration| (declaration.name, declaration.definition))
                .collect(),
        }
    }
}

/// This ensures the names in the configuration are distinct.
fn deserialize_context_entries<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<ContextEntryName, ContextEntryDefinition>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ContextEntriesVisitor;

    impl<'de> Visitor<'de> for ContextEntriesVisitor {
        type Value = BTreeMap<ContextEntryName, ContextEntryDefinition>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of distinct context entry names")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut entries = BTreeMap::new();
            while let Some((name, definition)) =
                map.next_entry::<ContextEntryName, ContextEntryDefinition>()?
            {
                if entries.insert(name.clone(), definition).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate context entry name `{name}`"
                    )));
                }
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(ContextEntriesVisitor)
}

impl ContextPolicy {
    /// Returns the named entry as a declaration, cloning only its definition.
    #[must_use]
    pub fn declaration(&self, name: &ContextEntryName) -> Option<ContextEntryDeclaration> {
        self.entries
            .get(name)
            .map(|definition| ContextEntryDeclaration {
                name: name.clone(),
                definition: definition.clone(),
            })
    }

    /// Returns configuration-local declaration errors.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        self.entries
            .iter()
            .flat_map(|(name, definition)| {
                definition.validation_errors(&format!("{path_prefix}.entries.{name}"))
            })
            .collect()
    }
}

/// Composite entry definition. The vector is sorted.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct ContextEntryDefinition(pub Vec<ContextEntryPart>);

impl ContextEntryDefinition {
    /// Sorts the parts into the canonical order that resolved policies use.
    pub fn normalize(&mut self) {
        self.0.sort_unstable();
    }

    /// Returns configuration-local definition errors.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        let mut output_names = BTreeSet::new();
        let mut value_references = BTreeSet::new();
        let mut conditions = BTreeSet::new();
        let mut value_member_count = 0usize;

        if self.0.is_empty() {
            errors.push(format!("{path_prefix} must contain at least one member"));
            return errors;
        }

        for (index, part) in self.0.iter().enumerate() {
            let name = match part {
                ContextEntryPart::TransportHeader { .. }
                | ContextEntryPart::AuthorizedIdentity { .. } => part
                    .member_name()
                    .expect("value-bearing part has a member name"),
                ContextEntryPart::Constant { name, .. }
                | ContextEntryPart::Randomness { name, .. } => name,
                ContextEntryPart::TransportHeaderMatch { name, value } => {
                    if !conditions.insert((name, value)) {
                        errors.push(format!(
                            "{path_prefix}[{index}] repeats transport-header condition for `{name}`"
                        ));
                    }
                    continue;
                }
            };

            value_member_count += 1;
            if !output_names.insert(name) {
                errors.push(format!(
                    "{path_prefix}[{index}] produces duplicate member name `{name}`"
                ));
            }
            if let Some((domain, source_name)) = part.referenced_source()
                && !value_references.insert((domain, source_name))
            {
                errors.push(format!(
                    "{path_prefix}[{index}] repeats reference `{source_name}`"
                ));
            }
        }
        if value_member_count == 0 {
            errors.push(format!(
                "{path_prefix} must contain at least one value-bearing member"
            ));
        }

        errors
    }
}

/// Configured source of a generated random context value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRandomnessKind {
    /// A time-ordered UUID version 7 rendered in canonical text form.
    Uuid7,
}

/// Single member of a composite entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextEntryPart {
    /// Includes a configured constant value.
    Constant {
        /// Member name within the composite entry.
        name: ContextEntryName,
        /// Constant UTF-8 value.
        value: String,
    },
    /// Includes a generated random value.
    Randomness {
        /// Member name within the composite entry.
        name: ContextEntryName,
        /// Random value generator.
        value: ContextRandomnessKind,
    },
    /// Includes values from a transport-header entry.
    TransportHeader {
        /// Exact source context entry name.
        name: ContextEntryName,
        /// Optional member name within the composite entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store_as: Option<ContextEntryName>,
    },
    /// Includes values from a verified authorized-identity entry.
    AuthorizedIdentity {
        /// Exact source context entry name.
        name: ContextEntryName,
        /// Optional member name within the composite entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store_as: Option<ContextEntryName>,
    },
    /// Requires a transport-header entry to contain an exact configured value.
    ///
    /// Header names match using ASCII case-insensitive transport semantics.
    /// Values compare as exact UTF-8 bytes, and any matching duplicate value
    /// satisfies this condition.
    TransportHeaderMatch {
        /// Exact source context entry name.
        name: ContextEntryName,
        /// Required text value.
        value: String,
    },
}

/// Context domains are separate areas of configuration and authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextDomain {
    /// Untrusted transport metadata.
    TransportHeader,
    /// Verified authorization claim.
    AuthorizedIdentity,
}

impl ContextEntryPart {
    /// Returns the authority domain and external name of a referenced member or condition.
    ///
    /// Domainless value sources such as constants and randomness return `None`.
    #[must_use]
    pub fn referenced_source(&self) -> Option<(ContextDomain, &ContextEntryName)> {
        match self {
            Self::TransportHeader { name, .. } | Self::TransportHeaderMatch { name, .. } => {
                Some((ContextDomain::TransportHeader, name))
            }
            Self::AuthorizedIdentity { name, .. } => {
                Some((ContextDomain::AuthorizedIdentity, name))
            }
            Self::Constant { .. } | Self::Randomness { .. } => None,
        }
    }

    /// Returns the resulting value-member name after applying `store_as`.
    #[must_use]
    pub fn member_name(&self) -> Option<&ContextEntryName> {
        match self {
            Self::TransportHeader { name, store_as }
            | Self::AuthorizedIdentity { name, store_as } => {
                Some(store_as.as_ref().unwrap_or(name))
            }
            Self::Constant { name, .. } | Self::Randomness { name, .. } => Some(name),
            Self::TransportHeaderMatch { .. } => None,
        }
    }
}
// Most config types derive JsonSchema. This enum is manual only because the
// config crate's test-only kube CRD generation requires a structural schema:
// kube rejects the derived internally tagged enum when each variant gives the
// shared `type` property a different singleton value. Properties stay at the
// root for structural compatibility, while Kubernetes CEL rules enforce the
// variant-specific field contract. Keep this schema aligned with serde and the
// CRD compatibility tests in engine.rs.
impl JsonSchema for ContextEntryPart {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ContextEntryPart".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "type": {
                    "type": "string",
                    "enum": [
                        "constant",
                        "randomness",
                        "transport_header",
                        "authorized_identity",
                        "transport_header_match"
                    ]
                },
                "name": generator.subschema_for::<ContextEntryName>(),
                "store_as": generator.subschema_for::<ContextEntryName>(),
                "value": {
                    "type": "string"
                }
            },
            "required": ["type", "name"],
            "additionalProperties": false,
            "x-kubernetes-validations": [
                {
                    "rule": "self.type in ['constant', 'randomness', 'transport_header_match'] ? has(self.value) : !has(self.value)",
                    "message": "`value` is required for constant, randomness, and transport_header_match and forbidden for referenced value-bearing members"
                },
                {
                    "rule": "self.type in ['transport_header', 'authorized_identity'] || !has(self.store_as)",
                    "message": "`store_as` is allowed only for transport_header and authorized_identity"
                },
                {
                    "rule": "self.name.matches('^[!-9;-~]+$')",
                    "message": "`name` must be a single printable ASCII name without `:`"
                },
                {
                    "rule": "!has(self.store_as) || self.store_as.matches('^[!-9;-~]+$')",
                    "message": "`store_as` must be a single printable ASCII name without `:`"
                },
                {
                    "rule": "self.type != 'randomness' || (has(self.value) && self.value == 'uuid7')",
                    "message": "`randomness` value must be `uuid7`"
                }
            ]
        })
    }
}

/// A named entry definition selected from a pipeline's resolved context policy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContextEntryDeclaration {
    /// Entry name, unique within the pipeline's visibility chain.
    pub name: ContextEntryName,
    /// Complete ordered definition.
    pub definition: ContextEntryDefinition,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: one composite entry mixes authorized-identity and transport-header members.
    /// Guarantees: both supported variants, aliases, source names, and order are preserved.
    #[test]
    fn parses_composite_entry_in_order() {
        let policy: ContextPolicy = serde_yaml::from_str(
            r#"
entries:
  product_user:
    - type: authorized_identity
      name: customer
      store_as: customer_id
    - type: transport_header
      name: workspace
"#,
        )
        .expect("valid context policy");

        let name = ContextEntryName::try_from("product_user").expect("valid name");
        let parts = &policy.entries.get(&name).expect("entry is present").0;
        assert!(matches!(
            &parts[0],
            ContextEntryPart::AuthorizedIdentity {
                store_as: Some(alias),
                ..
            } if alias.as_str() == "customer_id"
        ));
        assert!(matches!(
            &parts[1],
            ContextEntryPart::TransportHeader { name, .. }
                if name.as_str() == "workspace"
        ));
    }

    /// Scenario: composite parts configure qualified source or stored member names.
    /// Guarantees: every ContextEntryName field is rejected before semantic layout validation.
    #[test]
    fn rejects_qualified_part_and_stored_member_names() {
        for yaml in [
            "entries: {tenant: [{type: constant, name: 'scope:id', value: value}]}",
            "entries: {tenant: [{type: randomness, name: 'scope:id', value: uuid7}]}",
            "entries: {tenant: [{type: transport_header, name: 'scope:id'}]}",
            "entries: {tenant: [{type: transport_header, name: id, store_as: 'scope:id'}]}",
            "entries: {tenant: [{type: authorized_identity, name: 'scope:id'}]}",
            "entries: {tenant: [{type: authorized_identity, name: id, store_as: 'scope:id'}]}",
            "entries: {tenant: [{type: transport_header_match, name: 'scope:id', value: value}]}",
        ] {
            assert!(
                serde_yaml::from_str::<ContextPolicy>(yaml).is_err(),
                "{yaml}"
            );
        }
    }

    /// Scenario: a composite entry includes a configured constant member.
    /// Guarantees: the member name and UTF-8 value are retained without an external reference.
    #[test]
    fn parses_constant_member() {
        let policy: ContextPolicy = serde_yaml::from_str(
            r#"
entries:
  by_apikey:
    - type: constant
      name: http.header_scheme
      value: ApiKey
    - type: authorized_identity
      name: x-api-key
"#,
        )
        .expect("valid context policy");

        let name = ContextEntryName::try_from("by_apikey").expect("valid name");
        let parts = &policy.entries.get(&name).expect("entry is present").0;
        assert!(matches!(
            &parts[0],
            ContextEntryPart::Constant { name, value }
                if name.as_str() == "http.header_scheme" && value == "ApiKey"
        ));
        assert!(parts[0].referenced_source().is_none());
        assert_eq!(
            parts[0].member_name().map(ContextEntryName::as_str),
            Some("http.header_scheme")
        );
        assert!(policy.validation_errors("context").is_empty());
    }

    /// Scenario: a composite entry includes a named UUID v7 randomness member.
    /// Guarantees: the generator kind and member name are retained without an external reference.
    #[test]
    fn parses_randomness_member() {
        let policy: ContextPolicy = serde_yaml::from_str(
            r#"
entries:
  idempotency:
    - type: randomness
      name: id
      value: uuid7
"#,
        )
        .expect("valid context policy");

        let name = ContextEntryName::try_from("idempotency").expect("valid name");
        let parts = &policy.entries.get(&name).expect("entry is present").0;
        assert!(matches!(
            &parts[0],
            ContextEntryPart::Randomness {
                name,
                value: ContextRandomnessKind::Uuid7,
            } if name.as_str() == "id"
        ));
        assert!(parts[0].referenced_source().is_none());
        assert_eq!(
            parts[0].member_name().map(ContextEntryName::as_str),
            Some("id")
        );
        assert!(policy.validation_errors("context").is_empty());
    }

    /// Scenario: a constant member has an empty configured value.
    /// Guarantees: empty UTF-8 constants remain valid value-bearing members.
    #[test]
    fn accepts_empty_constant_value() {
        let policy = serde_yaml::from_str::<ContextPolicy>(
            "entries: {route: [{type: constant, name: route_name, value: ''}]}",
        )
        .expect("valid constant");

        assert!(policy.validation_errors("context").is_empty());
    }

    /// Scenario: a composite entry includes an exact transport-header condition.
    /// Guarantees: the condition name and value are retained without becoming a value member.
    #[test]
    fn parses_transport_header_match_condition() {
        let policy: ContextPolicy = serde_yaml::from_str(
            r#"
entries:
  product_user:
    - type: transport_header
      name: workspace
    - type: transport_header_match
      name: environment
      value: production
"#,
        )
        .expect("valid context policy");

        let name = ContextEntryName::try_from("product_user").expect("valid name");
        let parts = &policy.entries.get(&name).expect("entry is present").0;
        assert!(matches!(
            &parts[1],
            ContextEntryPart::TransportHeaderMatch { name, value }
                if name.as_str() == "environment" && value == "production"
        ));
        assert!(policy.validation_errors("context").is_empty());
    }

    /// Scenario: a context entry map repeats the exact same YAML key.
    /// Guarantees: deserialization rejects the duplicate instead of retaining the last definition.
    #[test]
    fn rejects_duplicate_entry_map_keys() {
        let error = serde_yaml::from_str::<ContextPolicy>(
            r#"
entries:
  tenant:
    - {type: transport_header, name: first}
  tenant:
    - {type: transport_header, name: second}
"#,
        )
        .expect_err("duplicate map key must fail");

        assert!(error.to_string().contains("duplicate context entry name"));
    }

    /// Scenario: a composite entry has no members.
    /// Guarantees: semantic validation rejects the empty declaration.
    #[test]
    fn rejects_empty_definitions() {
        let policy =
            serde_yaml::from_str::<ContextPolicy>("entries: {tenant: []}").expect("valid syntax");

        assert_eq!(
            policy.validation_errors("context"),
            ["context.entries.tenant must contain at least one member"]
        );
    }

    /// Scenario: two value members derive or specify the same output name.
    /// Guarantees: composite entries cannot expose ambiguous qualified member names.
    #[test]
    fn rejects_duplicate_output_member_names() {
        for yaml in [
            "entries: {tenant: [{type: transport_header, name: id}, {type: authorized_identity, name: id}]}",
            "entries: {tenant: [{type: transport_header, name: first, store_as: id}, {type: authorized_identity, name: second, store_as: id}]}",
            "entries: {tenant: [{type: constant, name: id, value: first}, {type: transport_header, name: id}]}",
            "entries: {tenant: [{type: randomness, name: id, value: uuid7}, {type: constant, name: id, value: first}]}",
        ] {
            let policy = serde_yaml::from_str::<ContextPolicy>(yaml).expect("valid syntax");
            assert!(!policy.validation_errors("context").is_empty(), "{yaml}");
        }
    }

    /// Scenario: a value source reference is repeated with a different member name.
    /// Guarantees: one source value cannot create redundant composite dimensions.
    #[test]
    fn rejects_duplicate_value_references() {
        let yaml = "entries: {tenant: [{type: transport_header, name: id, store_as: first}, {type: transport_header, name: id, store_as: second}]}";
        let policy = serde_yaml::from_str::<ContextPolicy>(yaml).expect("valid syntax");

        assert!(!policy.validation_errors("context").is_empty());
    }

    /// Scenario: a composite repeats an identical transport-header condition.
    /// Guarantees: redundant conditions are rejected while distinct values remain expressible.
    #[test]
    fn rejects_duplicate_transport_header_conditions() {
        let yaml = "entries: {tenant: [{type: transport_header, name: id}, {type: transport_header_match, name: environment, value: prod}, {type: transport_header_match, name: environment, value: prod}]}";
        let policy = serde_yaml::from_str::<ContextPolicy>(yaml).expect("valid syntax");

        assert_eq!(
            policy.validation_errors("context"),
            ["context.entries.tenant[2] repeats transport-header condition for `environment`"]
        );
    }

    /// Scenario: a composite contains conditions but exposes no value-bearing member.
    /// Guarantees: conditions cannot define a composite without a selectable field.
    #[test]
    fn rejects_condition_only_definitions() {
        let yaml =
            "entries: {tenant: [{type: transport_header_match, name: environment, value: prod}]}";
        let policy = serde_yaml::from_str::<ContextPolicy>(yaml).expect("valid syntax");

        assert_eq!(
            policy.validation_errors("context"),
            ["context.entries.tenant must contain at least one value-bearing member"]
        );
    }

    /// Scenario: different source types use the same entry name and one member is aliased.
    /// Guarantees: source type distinguishes references while stored member names stay unique.
    #[test]
    fn accepts_same_name_from_different_source_types_with_alias() {
        let yaml = "entries: {tenant: [{type: transport_header, name: id}, {type: authorized_identity, name: id, store_as: identity_id}]}";
        let policy = serde_yaml::from_str::<ContextPolicy>(yaml).expect("valid syntax");

        assert!(policy.validation_errors("context").is_empty());
    }

    /// Scenario: a part uses an unsupported variant, property, or randomness generator.
    /// Guarantees: strict serde rejects unknown variants, fields, and generator values.
    #[test]
    fn rejects_unsupported_variants_and_fields() {
        for yaml in [
            "entries: {tenant: [{type: transport_header, name: id, value: prod}]}",
            "entries: {tenant: [{type: authorized_identity, name: id, value: prod}]}",
            "entries: {tenant: [{type: constant, name: id}]}",
            "entries: {tenant: [{type: constant, name: id, value: value, store_as: other}]}",
            "entries: {tenant: [{type: randomness, value: uuid7}]}",
            "entries: {tenant: [{type: randomness, name: id}]}",
            "entries: {tenant: [{type: randomness, name: id, value: uuid4}]}",
            "entries: {tenant: [{type: randomness, name: id, value: uuid7, store_as: other}]}",
            "entries: {tenant: [{type: transport_header, name: id, alias: other}]}",
            "entries: {tenant: [{type: transport_header_match, name: id}]}",
            "entries: {tenant: [{type: transport_header_match, name: id, store_as: other, value: prod}]}",
            "entries: {tenant: [{type: unsupported, name: id}]}",
            "entries: {tenant: [{type: transport_header, ctx_ref: id}]}",
        ] {
            assert!(
                serde_yaml::from_str::<ContextPolicy>(yaml).is_err(),
                "{yaml}"
            );
        }
    }

    /// Scenario: a top-level entry key uses qualification syntax.
    /// Guarantees: declaration names remain unqualified logical entry names.
    #[test]
    fn rejects_qualified_top_level_names() {
        assert!(
            serde_yaml::from_str::<ContextPolicy>(
                "entries: {'product_user:customer_id': [{type: transport_header, name: id}]}"
            )
            .is_err()
        );
    }

    /// Scenario: schema is generated for context entry parts.
    /// Guarantees: common fields stay structural and variant-specific fields match serde.
    #[test]
    fn schema_exposes_supported_parts() {
        let schema = serde_json::to_value(schemars::schema_for!(ContextEntryPart))
            .expect("schema serializes");
        let rendered = schema.to_string();

        for variant in [
            "constant",
            "randomness",
            "transport_header",
            "authorized_identity",
            "transport_header_match",
        ] {
            assert!(rendered.contains(variant));
        }
        assert_eq!(schema["required"], serde_json::json!(["type", "name"]));
        assert!(schema["properties"].get("name").is_some());
        assert!(schema["properties"].get("ctx_ref").is_none());
        assert!(schema["properties"].get("store_as").is_some());
        assert!(schema["properties"].get("value").is_some());
        assert!(rendered.contains("additionalProperties"));

        let validations = schema["x-kubernetes-validations"]
            .as_array()
            .expect("variant validation");
        assert_eq!(validations.len(), 5);
        assert_eq!(
            validations[0]["rule"],
            "self.type in ['constant', 'randomness', 'transport_header_match'] ? has(self.value) : !has(self.value)"
        );
        assert_eq!(
            validations[1]["rule"],
            "self.type in ['transport_header', 'authorized_identity'] || !has(self.store_as)"
        );
        assert_eq!(validations[2]["rule"], "self.name.matches('^[!-9;-~]+$')");
        assert_eq!(
            validations[3]["rule"],
            "!has(self.store_as) || self.store_as.matches('^[!-9;-~]+$')"
        );
        assert_eq!(
            validations[4]["rule"],
            "self.type != 'randomness' || (has(self.value) && self.value == 'uuid7')"
        );
    }
}
