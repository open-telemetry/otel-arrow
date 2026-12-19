// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Runtime materialization for selected composite context entries.
//!
//! This module resolves the existing logical [`ContextProjection`] model. It
//! intentionally does not provide general consumer bindings, indexed lookups,
//! projector transforms, or outbound propagation.

use std::fmt;
use std::sync::Arc;

use otel_arrow_dfe_config::context::ContextEntryName;
use otel_arrow_dfe_config::context::policy::{
    ContextEntryDeclaration, ContextEntryPart, ContextRandomnessKind,
};
use otel_arrow_dfe_config::context::transport_headers::{
    TransportHeaders, TransportHeadersData, ValueKind,
};
use otel_arrow_dfe_config::error::Error;
use uuid::{NoContext, Timestamp, Uuid};

use super::{
    ContextDomain, ContextEntryId, ContextEntryLayout, ContextError, ContextFieldLayout,
    ContextLayout, ContextMember, ContextMemberSource, ContextProjection,
};

/// Immutable plan for materializing selected composites.
#[derive(Clone, Debug, Default)]
pub struct ContextMaterializationPlan {
    layout: Arc<ContextLayout>,
    declarations: Arc<[Arc<ContextEntryDeclaration>]>,
}

impl ContextMaterializationPlan {
    /// Compiles selected composites and their referenced fields.
    pub fn compile(declarations: &[ContextEntryDeclaration]) -> Result<Self, Error> {
        let mut declarations = declarations.to_vec();
        declarations.sort_by(|left, right| left.name.cmp(&right.name));
        let fields = declarations
            .iter()
            .flat_map(|declaration| declaration.definition.0.iter())
            .filter_map(ContextEntryPart::referenced_source)
            .map(|(domain, name)| ContextFieldLayout {
                name: match domain {
                    ContextDomain::TransportHeader => name
                        .as_str()
                        .to_ascii_lowercase()
                        .try_into()
                        .expect("lowercase context entry name remains valid"),
                    ContextDomain::AuthorizedIdentity => name.clone(),
                },
                domain,
            });
        let layout = ContextLayout::compile(fields, &declarations)?;
        let declarations = declarations
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();

        Ok(Self {
            layout: Arc::new(layout),
            declarations,
        })
    }

    /// Returns whether this plan has no composites to materialize.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layout.entries().is_empty()
    }

    /// Returns the logical layout used by this plan.
    #[must_use]
    pub fn layout(&self) -> &ContextLayout {
        &self.layout
    }

    /// Returns the sub-plan of composites with a member or condition that
    /// reads one of `headers`, with names compared ASCII case-insensitively
    /// as materialization matches stored transport headers.
    ///
    /// The sub-plan shares this plan's declarations, so entries it
    /// materializes match this plan's reads by pointer.
    pub(super) fn reading_transport_headers(
        &self,
        headers: &[ContextEntryName],
    ) -> Result<Self, Error> {
        let selected = self
            .declarations
            .iter()
            .filter(|declaration| {
                declaration
                    .definition
                    .0
                    .iter()
                    .filter_map(ContextEntryPart::referenced_source)
                    .any(|(domain, name)| {
                        domain == ContextDomain::TransportHeader
                            && headers
                                .iter()
                                .any(|header| header.as_str().eq_ignore_ascii_case(name.as_str()))
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Ok(Self::default());
        }
        let owned = selected
            .iter()
            .map(|declaration| declaration.as_ref().clone())
            .collect::<Vec<_>>();
        // Both lists are sorted by name, so compiled entries line up with `selected`.
        Ok(Self {
            declarations: selected.into(),
            ..Self::compile(&owned)?
        })
    }

    fn entries(
        &self,
    ) -> impl Iterator<Item = (&ContextEntryLayout, &Arc<ContextEntryDeclaration>)> {
        self.layout.entries().iter().zip(self.declarations.iter())
    }

    fn declaration(&self, entry: ContextEntryId) -> Option<&Arc<ContextEntryDeclaration>> {
        self.declarations.get(entry.index())
    }
}

/// Text or binary representation retained for one materialized value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextValueKind {
    /// UTF-8 text.
    Text,
    /// Arbitrary binary data.
    Binary,
}

/// Whether a source value was scalar or explicitly multi-valued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextValueCardinality {
    /// A scalar source value.
    One,
    /// A multi-valued source, including a one-element collection.
    Many,
}

/// One owned value retained in a materialized context.
#[derive(Clone, PartialEq, Eq)]
pub struct MaterializedContextValue {
    original_name: Option<Box<str>>,
    kind: ContextValueKind,
    bytes: Box<[u8]>,
}

impl fmt::Debug for MaterializedContextValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaterializedContextValue")
            .field("original_name", &self.original_name)
            .field("kind", &self.kind)
            .field("byte_len", &self.bytes.len())
            .finish()
    }
}

impl MaterializedContextValue {
    /// Creates one materialized value.
    #[must_use]
    pub fn new(
        original_name: Option<Box<str>>,
        kind: ContextValueKind,
        bytes: impl Into<Box<[u8]>>,
    ) -> Self {
        Self {
            original_name,
            kind,
            bytes: bytes.into(),
        }
    }

    /// Returns the original wire name when retained.
    #[must_use]
    pub fn original_name(&self) -> Option<&str> {
        self.original_name.as_deref()
    }

    /// Returns whether the value is text or binary.
    #[must_use]
    pub const fn kind(&self) -> ContextValueKind {
        self.kind
    }

    /// Returns the raw value bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the value as UTF-8 when valid.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes).ok()
    }
}

/// Values supplied by one primitive or materialized member.
#[derive(Clone, PartialEq, Eq)]
pub struct MaterializedContextValues {
    cardinality: ContextValueCardinality,
    values: Box<[MaterializedContextValue]>,
}

impl fmt::Debug for MaterializedContextValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaterializedContextValues")
            .field("cardinality", &self.cardinality)
            .field("value_count", &self.values.len())
            .finish()
    }
}

impl MaterializedContextValues {
    /// Creates a cardinality-preserving value collection.
    ///
    /// Multi-valued sources may be present with no values. Scalar sources must
    /// contain exactly one value.
    #[must_use]
    pub fn new(
        cardinality: ContextValueCardinality,
        values: impl Into<Box<[MaterializedContextValue]>>,
    ) -> Option<Self> {
        let values = values.into();
        match cardinality {
            ContextValueCardinality::One if values.len() != 1 => None,
            ContextValueCardinality::One | ContextValueCardinality::Many => Some(Self {
                cardinality,
                values,
            }),
        }
    }

    fn text(value: impl Into<Box<[u8]>>) -> Self {
        Self {
            cardinality: ContextValueCardinality::One,
            values: Box::new([MaterializedContextValue::new(
                None,
                ContextValueKind::Text,
                value,
            )]),
        }
    }

    /// Returns the source cardinality.
    #[must_use]
    pub const fn cardinality(&self) -> ContextValueCardinality {
        self.cardinality
    }

    /// Returns the retained values.
    #[must_use]
    pub fn values(&self) -> &[MaterializedContextValue] {
        &self.values
    }
}

/// Supplies primitive field values to the materializer.
pub trait ContextValueSource {
    /// Copies the values for one logical primitive field.
    fn values(&self, field: &ContextFieldLayout) -> Option<MaterializedContextValues>;
}

/// One named member of a materialized composite.
#[derive(Clone, PartialEq, Eq)]
pub struct MaterializedContextMember {
    name: ContextEntryName,
    values: MaterializedContextValues,
}

impl fmt::Debug for MaterializedContextMember {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaterializedContextMember")
            .field("name", &self.name)
            .field("values", &self.values)
            .finish()
    }
}

impl MaterializedContextMember {
    /// Returns the configured member name.
    #[must_use]
    pub const fn name(&self) -> &ContextEntryName {
        &self.name
    }

    /// Returns the member values.
    #[must_use]
    pub const fn values(&self) -> &MaterializedContextValues {
        &self.values
    }
}

/// One present composite and its materialized members.
#[derive(Clone, PartialEq, Eq)]
pub struct MaterializedContextEntry {
    name: ContextEntryName,
    members: Box<[MaterializedContextMember]>,
    provenance: Arc<ContextEntryDeclaration>,
}

impl fmt::Debug for MaterializedContextEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaterializedContextEntry")
            .field("name", &self.name)
            .field("members", &self.members)
            .finish()
    }
}

impl MaterializedContextEntry {
    /// Returns the composite name.
    #[must_use]
    pub const fn name(&self) -> &ContextEntryName {
        &self.name
    }

    /// Returns all materialized members in canonical name order.
    #[must_use]
    pub fn members(&self) -> &[MaterializedContextMember] {
        &self.members
    }

    /// Finds one materialized member by configured name.
    #[must_use]
    pub fn member(&self, name: &ContextEntryName) -> Option<&MaterializedContextMember> {
        self.members
            .binary_search_by(|member| member.name.cmp(name))
            .ok()
            .map(|index| &self.members[index])
    }

    fn matches_declaration(&self, declaration: &Arc<ContextEntryDeclaration>) -> bool {
        Arc::ptr_eq(&self.provenance, declaration)
            || self.provenance.as_ref() == declaration.as_ref()
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct MaterializedContextStorage {
    transport_headers: Option<TransportHeadersData>,
    entries: Arc<[MaterializedContextEntry]>,
}

/// Immutable composites materialized for one pdata context.
///
/// The empty form is one nullable thin pointer and allocates only when at
/// least one selected composite is present.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct MaterializedContext {
    storage: Option<Arc<MaterializedContextStorage>>,
}

impl fmt::Debug for MaterializedContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaterializedContext")
            .field("entries", &self.entries())
            .finish()
    }
}

impl MaterializedContext {
    /// Returns whether no composites are materialized.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries().is_empty()
    }

    /// Returns all present composites in canonical name order.
    #[must_use]
    pub fn entries(&self) -> &[MaterializedContextEntry] {
        self.storage
            .as_deref()
            .map_or(&[], |storage| storage.entries.as_ref())
    }

    /// Finds one present composite.
    #[must_use]
    pub fn entry(&self, name: &ContextEntryName) -> Option<&MaterializedContextEntry> {
        self.entries()
            .binary_search_by(|entry| entry.name.cmp(name))
            .ok()
            .map(|index| &self.entries()[index])
    }

    /// Returns captured transport headers stored in this context.
    #[must_use]
    pub fn transport_headers(&self) -> Option<&TransportHeadersData> {
        self.storage
            .as_deref()
            .and_then(|storage| storage.transport_headers.as_ref())
    }

    /// Replaces captured transport headers while retaining materialized entries.
    pub fn set_transport_headers(&mut self, headers: TransportHeaders) {
        let transport_headers = headers.into_data();
        if self.storage.is_none() {
            if transport_headers.is_none() {
                return;
            }
            self.storage = Some(Arc::new(MaterializedContextStorage {
                transport_headers,
                entries: Arc::from([]),
            }));
            return;
        }
        let storage = Arc::make_mut(
            self.storage
                .as_mut()
                .expect("materialized context storage is present"),
        );
        storage.transport_headers = transport_headers;
        if storage.transport_headers.is_none() && storage.entries.is_empty() {
            self.storage = None;
        }
    }

    /// Takes captured transport headers while retaining materialized entries.
    #[must_use]
    pub fn take_transport_headers(&mut self) -> Option<TransportHeaders> {
        let storage = self.storage.as_mut()?;
        let storage = Arc::make_mut(storage);
        let headers = storage
            .transport_headers
            .take()
            .map(TransportHeaders::from_data);
        if storage.entries.is_empty() {
            self.storage = None;
        }
        headers
    }

    fn is_materialized(
        &self,
        entry: &ContextEntryLayout,
        declaration: &Arc<ContextEntryDeclaration>,
    ) -> bool {
        self.entry(&entry.name)
            .is_some_and(|materialized| materialized.matches_declaration(declaration))
    }

    /// Materializes composites not already present under the same declaration.
    ///
    /// Existing entries are retained only when their originating declaration
    /// matches the destination plan. A same-named entry with different
    /// provenance is removed before the destination presence gate is evaluated.
    ///
    /// A retained entry is a snapshot: repeated calls with the same declaration
    /// do not reread source values or re-evaluate its presence gate.
    pub fn materialize(
        &mut self,
        plan: &ContextMaterializationPlan,
        source: &impl ContextValueSource,
    ) {
        if plan.is_empty() {
            return;
        }
        if plan
            .entries()
            .all(|(entry, declaration)| self.is_materialized(entry, declaration))
        {
            return;
        }

        let fields = plan
            .layout
            .fields()
            .iter()
            .map(|field| source.values(field))
            .collect::<Vec<_>>();
        self.materialize_fields(plan, fields);
    }

    /// Materializes composites using transport headers already stored in this context.
    pub fn materialize_with_stored_transport(
        &mut self,
        plan: &ContextMaterializationPlan,
        source: &impl ContextValueSource,
    ) {
        if plan.is_empty() {
            return;
        }
        if plan
            .entries()
            .all(|(entry, declaration)| self.is_materialized(entry, declaration))
        {
            return;
        }
        let fields = self.stored_fields(plan, source);
        self.materialize_fields(plan, fields);
    }

    /// Re-forms `plan`'s composites from the values now stored in this
    /// context, after an edit changed transport headers they read.
    ///
    /// Unlike [`Self::materialize`], present composites are not snapshots:
    /// each one in `plan` is re-evaluated. A composite whose presence gate and
    /// required fields hold is updated, keeping the random member values of an
    /// entry already present under the same declaration and otherwise taking
    /// them from `randomness`. A composite that no longer holds is removed.
    /// Composites outside `plan` are kept as they are.
    pub(super) fn reform(
        &mut self,
        plan: &ContextMaterializationPlan,
        source: &impl ContextValueSource,
        randomness: &mut SharedRandomness,
    ) {
        if plan.is_empty() {
            return;
        }
        let fields = self.stored_fields(plan, source);
        let storage = self
            .storage
            .get_or_insert_with(|| Arc::new(MaterializedContextStorage::default()));
        let storage = Arc::make_mut(storage);
        let mut entries = storage.entries.as_ref().to_vec();
        for (entry_index, (entry, declaration)) in plan.entries().enumerate() {
            let previous = entries
                .iter()
                .position(|materialized| materialized.name == entry.name)
                .map(|index| entries.remove(index))
                .filter(|previous| previous.matches_declaration(declaration));
            if !entry_present(entry, &fields) {
                continue;
            }
            let members = entry_members(entry, &fields, |member_index, member, kind| {
                previous
                    .as_ref()
                    .and_then(|previous| previous.member(&member.name))
                    .map(|previous| previous.values.clone())
                    .unwrap_or_else(|| randomness.values(entry_index, member_index, kind))
            });
            entries.push(MaterializedContextEntry {
                name: entry.name.clone(),
                members,
                provenance: previous
                    .map_or_else(|| Arc::clone(declaration), |previous| previous.provenance),
            });
        }
        entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        storage.entries = entries.into();
        if storage.transport_headers.is_none() && storage.entries.is_empty() {
            self.storage = None;
        }
    }

    /// Reads `plan`'s fields: transport headers from this context's stored
    /// headers, other domains from `source`.
    fn stored_fields(
        &self,
        plan: &ContextMaterializationPlan,
        source: &impl ContextValueSource,
    ) -> Vec<Option<MaterializedContextValues>> {
        plan.layout
            .fields()
            .iter()
            .map(|field| match field.domain {
                ContextDomain::TransportHeader => self.transport_values(field),
                ContextDomain::AuthorizedIdentity => source.values(field),
            })
            .collect()
    }

    fn transport_values(&self, field: &ContextFieldLayout) -> Option<MaterializedContextValues> {
        let values = self
            .transport_headers()?
            .iter()
            .filter(|header| {
                header
                    .name
                    .as_str()
                    .eq_ignore_ascii_case(field.name.as_str())
            })
            .map(|header| {
                MaterializedContextValue::new(
                    Some(Box::from(header.wire_name())),
                    match header.value.value_kind {
                        ValueKind::Text => ContextValueKind::Text,
                        ValueKind::Binary => ContextValueKind::Binary,
                    },
                    header.value.bytes,
                )
            })
            .collect::<Vec<_>>();
        if values.is_empty() {
            return None;
        }
        let cardinality = if values.len() == 1 {
            ContextValueCardinality::One
        } else {
            ContextValueCardinality::Many
        };
        MaterializedContextValues::new(cardinality, values.into_boxed_slice())
    }

    fn materialize_fields(
        &mut self,
        plan: &ContextMaterializationPlan,
        fields: Vec<Option<MaterializedContextValues>>,
    ) {
        let storage = self
            .storage
            .get_or_insert_with(|| Arc::new(MaterializedContextStorage::default()));
        let storage = Arc::make_mut(storage);
        let mut entries = storage.entries.as_ref().to_vec();
        for (entry, declaration) in plan.entries() {
            if let Some(index) = entries
                .iter()
                .position(|materialized| materialized.name == entry.name)
            {
                if entries[index].matches_declaration(declaration) {
                    continue;
                }
                _ = entries.remove(index);
            }
            if !entry_present(entry, &fields) {
                continue;
            }
            entries.push(MaterializedContextEntry {
                name: entry.name.clone(),
                members: entry_members(entry, &fields, |_, _, kind| random_values(kind)),
                provenance: Arc::clone(declaration),
            });
        }
        entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        storage.entries = entries.into();
        if storage.transport_headers.is_none() && storage.entries.is_empty() {
            self.storage = None;
        }
    }

    /// Resolves a materialized composite projection.
    ///
    /// Returns `Ok(None)` when the entry is not materialized. Fails when
    /// the context does not meet the node requirements.
    pub fn resolve<'a>(
        &'a self,
        plan: &'a ContextMaterializationPlan,
        projection: &'a ContextProjection,
    ) -> Result<Option<MaterializedContextProjection<'a>>, ContextError> {
        let ContextProjection::Composite {
            layout,
            entry,
            members,
        } = projection
        else {
            return Err(ContextError::ContextMismatch);
        };
        let layout = plan
            .layout
            .projected_entry(layout, *entry, members)
            .ok_or(ContextError::ContextMismatch)?;
        let declaration = plan
            .declaration(*entry)
            .ok_or(ContextError::ContextMismatch)?;
        let Some(materialized) = self.entry(&layout.name) else {
            return Ok(None);
        };
        if !materialized.matches_declaration(declaration)
            || !members
                .iter()
                .all(|member| materialized.member(&member.name).is_some())
        {
            return Err(ContextError::ContextMismatch);
        }
        Ok(Some(MaterializedContextProjection {
            entry: materialized,
            members,
        }))
    }
}

/// Returns whether `entry`'s presence gate holds and its field members are present.
fn entry_present(entry: &ContextEntryLayout, fields: &[Option<MaterializedContextValues>]) -> bool {
    entry.conditions.iter().all(|condition| {
        fields[condition.field.index()]
            .as_ref()
            .is_some_and(|values| {
                values
                    .values
                    .iter()
                    .any(|value| value.bytes.as_ref() == condition.value.as_ref())
            })
    }) && entry.members.iter().all(|member| match member.source {
        ContextMemberSource::Field(field) => fields[field.index()].is_some(),
        ContextMemberSource::Constant(_) | ContextMemberSource::Randomness(_) => true,
    })
}

/// Builds the members of an entry that [`entry_present`] accepted, asking
/// `random` for each random member by its position in `entry.members`.
fn entry_members(
    entry: &ContextEntryLayout,
    fields: &[Option<MaterializedContextValues>],
    mut random: impl FnMut(usize, &ContextMember, ContextRandomnessKind) -> MaterializedContextValues,
) -> Box<[MaterializedContextMember]> {
    entry
        .members
        .iter()
        .enumerate()
        .map(|(index, member)| MaterializedContextMember {
            name: member.name.clone(),
            values: match &member.source {
                ContextMemberSource::Field(field) => fields[field.index()]
                    .clone()
                    .expect("required field presence was checked"),
                ContextMemberSource::Constant(value) => {
                    MaterializedContextValues::text(value.as_bytes().to_vec())
                }
                ContextMemberSource::Randomness(kind) => random(index, member, *kind),
            },
        })
        .collect()
}

/// Generates one fresh random member value.
fn random_values(kind: ContextRandomnessKind) -> MaterializedContextValues {
    match kind {
        ContextRandomnessKind::Uuid7 => MaterializedContextValues::text(
            Uuid::new_v7(Timestamp::now(NoContext))
                .to_string()
                .into_bytes(),
        ),
    }
}

/// Random member values for composites that re-forming makes present,
/// generated on first use and then reused, so every output formed from one
/// input shares them.
///
/// Keys are positions in the re-formed plan, so one instance must be used
/// with one plan only.
#[derive(Debug, Default)]
pub(super) struct SharedRandomness {
    /// Generated values keyed by entry and member position.
    values: Vec<((usize, usize), MaterializedContextValues)>,
}

impl SharedRandomness {
    /// Returns the values for one random member, generating them on first use.
    fn values(
        &mut self,
        entry: usize,
        member: usize,
        kind: ContextRandomnessKind,
    ) -> MaterializedContextValues {
        let key = (entry, member);
        if let Some((_, values)) = self.values.iter().find(|(stored, _)| *stored == key) {
            return values.clone();
        }
        let values = random_values(kind);
        self.values.push((key, values.clone()));
        values
    }
}

/// Borrowed minimal resolver result for an existing composite projection.
#[derive(Clone, Copy, Debug)]
pub struct MaterializedContextProjection<'a> {
    entry: &'a MaterializedContextEntry,
    members: &'a [ContextMember],
}

impl<'a> MaterializedContextProjection<'a> {
    /// Returns the enclosing composite name.
    #[must_use]
    pub const fn entry_name(&self) -> &ContextEntryName {
        &self.entry.name
    }

    /// Visits selected members in projection order.
    pub fn visit_members(&self, mut visit: impl FnMut(&'a MaterializedContextMember)) {
        for selected in self.members {
            visit(
                self.entry
                    .member(&selected.name)
                    .expect("resolved projection member is materialized"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdata_context::Metadata;
    use otel_arrow_dfe_config::context::policy::ContextEntryDefinition;
    use otel_arrow_dfe_config::context::transport_headers::{TransportHeader, ValueKind};
    use std::collections::BTreeMap;

    fn name(value: &str) -> ContextEntryName {
        value.try_into().expect("valid context entry name")
    }

    fn declaration(parts: Vec<ContextEntryPart>) -> ContextEntryDeclaration {
        ContextEntryDeclaration {
            name: name("request"),
            definition: ContextEntryDefinition(parts),
        }
    }

    #[derive(Default)]
    struct TestSource {
        values: BTreeMap<(ContextDomain, ContextEntryName), MaterializedContextValues>,
    }

    impl ContextValueSource for TestSource {
        fn values(&self, field: &ContextFieldLayout) -> Option<MaterializedContextValues> {
            self.values
                .get(&(field.domain, field.name.clone()))
                .cloned()
        }
    }

    fn text(value: &str) -> MaterializedContextValues {
        MaterializedContextValues::text(value.as_bytes().to_vec())
    }

    /// Scenario: a selected composite contains only configured domainless values.
    /// Guarantees: constants and UUID-v7 randomness materialize without primitive inputs.
    #[test]
    fn materializes_domainless_members() {
        let plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::Constant {
                name: name("route"),
                value: "otlp-http-json".to_owned(),
            },
            ContextEntryPart::Randomness {
                name: name("id"),
                value: ContextRandomnessKind::Uuid7,
            },
        ])])
        .expect("plan compiles");
        let mut context = MaterializedContext::default();

        context.materialize(&plan, &TestSource::default());

        let entry = context.entry(&name("request")).expect("entry is present");
        assert_eq!(
            entry
                .member(&name("route"))
                .expect("constant member")
                .values()
                .values()[0]
                .as_str(),
            Some("otlp-http-json")
        );
        let generated = entry
            .member(&name("id"))
            .expect("random member")
            .values()
            .values()[0]
            .as_str()
            .expect("UUID is text");
        assert_eq!(
            Uuid::parse_str(generated)
                .expect("valid UUID")
                .get_version_num(),
            7
        );
    }

    /// Scenario: a pipeline plan holds composites reading a differently cased
    /// `Partition` header, matching on `partition`, and reading only `tenant`;
    /// an edit adds `partition`.
    /// Guarantees: the dependent sub-plan holds exactly the composites that
    /// read `partition` case-insensitively, each sharing the pipeline plan's
    /// declaration by pointer, so re-formed entries take the pointer fast path
    /// on downstream reads.
    #[test]
    fn dependent_sub_plan_shares_pipeline_declarations() {
        let named = |entry: &str, parts| ContextEntryDeclaration {
            name: name(entry),
            definition: ContextEntryDefinition(parts),
        };
        let plan = ContextMaterializationPlan::compile(&[
            named(
                "tenant_only",
                vec![ContextEntryPart::TransportHeader {
                    name: name("tenant"),
                    store_as: None,
                }],
            ),
            named(
                "reads",
                vec![ContextEntryPart::TransportHeader {
                    name: name("Partition"),
                    store_as: None,
                }],
            ),
            named(
                "gated",
                vec![
                    ContextEntryPart::TransportHeaderMatch {
                        name: name("partition"),
                        value: "0".to_owned(),
                    },
                    ContextEntryPart::Constant {
                        name: name("route"),
                        value: "zero".to_owned(),
                    },
                ],
            ),
        ])
        .expect("plan compiles");

        let dependents = plan
            .reading_transport_headers(&[name("partition")])
            .expect("sub-plan compiles");

        let names = dependents
            .entries()
            .map(|(entry, declaration)| {
                assert_eq!(entry.name, declaration.name);
                let shared = plan
                    .declarations
                    .iter()
                    .find(|candidate| candidate.name == declaration.name)
                    .expect("declaration from the pipeline plan");
                assert!(Arc::ptr_eq(shared, declaration));
                entry.name.as_str().to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["gated", "reads"]);
    }

    /// Scenario: detached metadata appends a partition header beside a materialized composite.
    /// Guarantees: the original headers remain unchanged while both metadata values share the
    /// materialized entry backing and the detached context retains its snapshot.
    #[test]
    fn stores_transport_headers_with_materialized_entries() {
        let plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::TransportHeader {
                name: name("workspace"),
                store_as: Some(name("workspace_id")),
            },
            ContextEntryPart::Constant {
                name: name("route"),
                value: "otlp-grpc".to_owned(),
            },
        ])])
        .expect("plan compiles");
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::captured(
            name("workspace"),
            "x-workspace",
            true,
            ValueKind::Text,
            b"acme".as_slice(),
        ));
        let mut metadata = Metadata::default();
        metadata.set_transport_headers(headers.clone());
        metadata.materialize_context(&plan);

        let materialized = metadata
            .materialized_context()
            .expect("context is materialized");
        let entry = materialized
            .entry(&name("request"))
            .expect("entry is present");
        assert_eq!(
            entry
                .member(&name("workspace_id"))
                .expect("workspace member")
                .values()
                .values()[0]
                .bytes(),
            b"acme"
        );
        let original_entries = Arc::clone(
            &materialized
                .storage
                .as_ref()
                .expect("context storage")
                .entries,
        );

        let mut detached = metadata.clone();
        let mut detached_headers = detached.take_transport_headers().expect("detached headers");
        assert_eq!(detached_headers, headers);
        detached_headers.push(TransportHeader::text(name("partition"), b"first"));
        detached.set_transport_headers(detached_headers);

        let detached_materialized = detached
            .materialized_context()
            .expect("detached context is materialized");
        let detached_storage = detached_materialized
            .storage
            .as_ref()
            .expect("detached storage");
        assert!(Arc::ptr_eq(&original_entries, &detached_storage.entries));
        assert!(detached_materialized.entry(&name("request")).is_some());
        assert_eq!(
            detached
                .transport_headers()
                .expect("detached headers")
                .len(),
            2
        );
        assert_eq!(
            metadata.transport_headers().expect("original headers"),
            &headers
        );
    }

    /// Scenario: a random member is materialized repeatedly for one context.
    /// Guarantees: the generated UUID remains stable for the context lifetime.
    #[test]
    fn retains_generated_value() {
        let plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::Randomness {
                name: name("id"),
                value: ContextRandomnessKind::Uuid7,
            },
        ])])
        .expect("plan compiles");
        let mut context = MaterializedContext::default();
        context.materialize(&plan, &TestSource::default());
        let first = context.clone();

        context.materialize(&plan, &TestSource::default());

        assert_eq!(context, first);
    }

    /// Scenario: a fully formed arrival reaches stored-transport materialization again.
    /// Guarantees: the complete plan reuses its storage without reading identity or regenerating randomness.
    #[test]
    fn complete_arrival_skips_stored_transport_materialization() {
        use crate::capability::auth::AuthorizedIdentity;
        use crate::pdata_context::{Arrival, ArrivalBinding, ArrivalHeaders};

        struct UnexpectedRead;
        impl ContextValueSource for UnexpectedRead {
            fn values(&self, _: &ContextFieldLayout) -> Option<MaterializedContextValues> {
                panic!("a complete plan must not read its inputs again")
            }
        }

        let binding = ArrivalBinding {
            header_capture: None,
            authorized_identity_capture: Some(
                serde_json::from_value(serde_json::json!([
                    {"claim": "sub", "store_as": "tenant"}
                ]))
                .expect("identity policy"),
            ),
            materialization: ContextMaterializationPlan::compile(&[declaration(vec![
                ContextEntryPart::AuthorizedIdentity {
                    name: name("tenant"),
                    store_as: None,
                },
                ContextEntryPart::Randomness {
                    name: name("id"),
                    value: ContextRandomnessKind::Uuid7,
                },
            ])])
            .expect("materialization plan"),
        };
        let identity = AuthorizedIdentity::new().with_subject("verified");
        let (metadata, _) = binding
            .form(Arrival {
                headers: ArrivalHeaders::Pairs(&[]),
                identity: Some(&identity),
                peer: None,
            })
            .expect("arrival forms");
        let mut context = metadata
            .materialized_context()
            .expect("formed context")
            .clone();
        let storage = Arc::clone(context.storage.as_ref().expect("formed storage"));

        context.materialize_with_stored_transport(&binding.materialization, &UnexpectedRead);

        assert!(Arc::ptr_eq(
            &storage,
            context.storage.as_ref().expect("unchanged storage")
        ));
    }

    /// Scenario: separately compiled plans contain the same randomness declaration.
    /// Guarantees: structural declaration provenance retains the generated UUID across plans.
    #[test]
    fn retains_generated_value_across_identical_plans() {
        let declaration = declaration(vec![ContextEntryPart::Randomness {
            name: name("id"),
            value: ContextRandomnessKind::Uuid7,
        }]);
        let first_plan = ContextMaterializationPlan::compile(std::slice::from_ref(&declaration))
            .expect("first plan compiles");
        let second_plan =
            ContextMaterializationPlan::compile(&[declaration]).expect("second plan compiles");
        let mut context = MaterializedContext::default();
        context.materialize(&first_plan, &TestSource::default());
        let first = context.clone();

        context.materialize(&second_plan, &TestSource::default());

        assert_eq!(context, first);
    }

    /// Scenario: source values and a satisfied presence gate change after materialization.
    /// Guarantees: the same declaration retains its original member snapshot and presence.
    #[test]
    fn retains_source_snapshot_for_same_declaration() {
        let plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::TransportHeader {
                name: name("workspace"),
                store_as: None,
            },
            ContextEntryPart::TransportHeaderMatch {
                name: name("environment"),
                value: "production".to_owned(),
            },
            ContextEntryPart::Constant {
                name: name("route"),
                value: "dedicated".to_owned(),
            },
        ])])
        .expect("plan compiles");
        let mut source = TestSource::default();
        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("workspace")),
            text("acme"),
        );
        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("environment")),
            text("production"),
        );
        let mut context = MaterializedContext::default();
        context.materialize(&plan, &source);

        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("workspace")),
            text("other"),
        );
        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("environment")),
            text("staging"),
        );
        context.materialize(&plan, &source);

        let entry = context
            .entry(&name("request"))
            .expect("snapshot remains present");
        assert_eq!(
            entry
                .member(&name("workspace"))
                .expect("workspace member")
                .values()
                .values()[0]
                .as_str(),
            Some("acme")
        );
    }

    /// Scenario: a detached context reaches a same-named destination declaration with a new gate.
    /// Guarantees: reading stale provenance is a mismatch error; materializing removes the old
    /// value and re-evaluates the destination.
    #[test]
    fn re_evaluates_same_name_entry_with_different_provenance() {
        let upstream_plan =
            ContextMaterializationPlan::compile(&[declaration(vec![ContextEntryPart::Constant {
                name: name("route"),
                value: "upstream".to_owned(),
            }])])
            .expect("upstream plan compiles");
        let destination_plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::TransportHeaderMatch {
                name: name("environment"),
                value: "production".to_owned(),
            },
            ContextEntryPart::Constant {
                name: name("route"),
                value: "destination".to_owned(),
            },
        ])])
        .expect("destination plan compiles");
        let projection = destination_plan
            .layout()
            .resolve_member(&name("request"), &name("route"))
            .expect("destination projection resolves");
        let mut context = MaterializedContext::default();
        context.materialize(&upstream_plan, &TestSource::default());
        let mut detached = context.clone();

        assert!(matches!(
            detached.resolve(&destination_plan, &projection),
            Err(ContextError::ContextMismatch)
        ));
        detached.materialize(&destination_plan, &TestSource::default());

        assert!(detached.entry(&name("request")).is_none());
        assert!(matches!(
            detached.resolve(&destination_plan, &projection),
            Ok(None)
        ));

        let mut source = TestSource::default();
        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("environment")),
            text("production"),
        );
        detached.materialize(&destination_plan, &source);

        let entry = detached
            .entry(&name("request"))
            .expect("destination entry is present");
        assert_eq!(
            entry
                .member(&name("route"))
                .expect("destination route")
                .values()
                .values()[0]
                .as_str(),
            Some("destination")
        );
    }

    /// Scenario: two independent pdata contexts use the same randomness plan.
    /// Guarantees: each context receives its own UUID-v7 value.
    #[test]
    fn generates_distinct_values_per_context() {
        let plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::Randomness {
                name: name("id"),
                value: ContextRandomnessKind::Uuid7,
            },
        ])])
        .expect("plan compiles");
        let mut first = MaterializedContext::default();
        let mut second = MaterializedContext::default();

        first.materialize(&plan, &TestSource::default());
        second.materialize(&plan, &TestSource::default());

        assert_ne!(first, second);
    }

    /// Scenario: a constant member has one required field and one matching condition.
    /// Guarantees: missing fields or failed conditions omit the whole composite.
    #[test]
    fn enforces_composite_presence_gate() {
        let declaration = declaration(vec![
            ContextEntryPart::TransportHeader {
                name: name("workspace"),
                store_as: None,
            },
            ContextEntryPart::TransportHeaderMatch {
                name: name("environment"),
                value: "production".to_owned(),
            },
            ContextEntryPart::Constant {
                name: name("route"),
                value: "dedicated".to_owned(),
            },
        ]);
        let plan = ContextMaterializationPlan::compile(&[declaration]).expect("plan compiles");
        let mut source = TestSource::default();
        let mut context = MaterializedContext::default();

        context.materialize(&plan, &source);
        assert!(context.is_empty());

        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("workspace")),
            text("acme"),
        );
        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("environment")),
            text("staging"),
        );
        context.materialize(&plan, &source);
        assert!(context.is_empty());

        _ = source.values.insert(
            (ContextDomain::TransportHeader, name("environment")),
            text("production"),
        );
        context.materialize(&plan, &source);
        assert!(context.entry(&name("request")).is_some());
    }

    /// Scenario: a caller resolves one member from a materialized composite.
    /// Guarantees: the minimal resolver returns only the existing projection selection.
    #[test]
    fn resolves_existing_composite_projection() {
        let plan = ContextMaterializationPlan::compile(&[declaration(vec![
            ContextEntryPart::Constant {
                name: name("route"),
                value: "otlp-http-json".to_owned(),
            },
            ContextEntryPart::Randomness {
                name: name("id"),
                value: ContextRandomnessKind::Uuid7,
            },
        ])])
        .expect("plan compiles");
        let projection = plan
            .layout()
            .resolve_member(&name("request"), &name("route"))
            .expect("projection resolves");
        let mut context = MaterializedContext::default();
        context.materialize(&plan, &TestSource::default());
        let resolved = context
            .resolve(&plan, &projection)
            .expect("projection matches")
            .expect("projection is materialized");
        let mut selected = Vec::new();

        resolved.visit_members(|member| selected.push(member.name().clone()));

        assert_eq!(selected, [name("route")]);
    }

    /// Scenario: a projection from an independently compiled layout is resolved against this plan.
    /// Guarantees: layout-local entry identifiers cannot select an unrelated materialized entry;
    /// resolution fails with a mismatch error instead of reporting absence.
    #[test]
    fn rejects_projection_from_another_layout() {
        let declaration = declaration(vec![ContextEntryPart::Constant {
            name: name("route"),
            value: "otlp-http-json".to_owned(),
        }]);
        let plan = ContextMaterializationPlan::compile(std::slice::from_ref(&declaration))
            .expect("plan compiles");
        let other_plan =
            ContextMaterializationPlan::compile(&[declaration]).expect("other plan compiles");
        let projection = other_plan
            .layout()
            .resolve_member(&name("request"), &name("route"))
            .expect("projection resolves");
        let mut context = MaterializedContext::default();
        context.materialize(&plan, &TestSource::default());

        assert!(matches!(
            context.resolve(&plan, &projection),
            Err(ContextError::ContextMismatch)
        ));
    }

    /// Scenario: a caller alters the descriptors in a projection from the correct layout.
    /// Guarantees: resolution accepts only canonical members selected from that layout and
    /// fails with a mismatch error otherwise.
    #[test]
    fn rejects_projection_with_tampered_members() {
        let plan =
            ContextMaterializationPlan::compile(&[declaration(vec![ContextEntryPart::Constant {
                name: name("route"),
                value: "otlp-http-json".to_owned(),
            }])])
            .expect("plan compiles");
        let projection = plan
            .layout()
            .resolve_member(&name("request"), &name("route"))
            .expect("projection resolves");
        let ContextProjection::Composite { layout, entry, .. } = projection else {
            panic!("member projection must be composite");
        };
        let projection = ContextProjection::Composite {
            layout,
            entry,
            members: Box::new([ContextMember {
                name: name("route"),
                source: ContextMemberSource::Constant("altered".into()),
            }]),
        };
        let mut context = MaterializedContext::default();
        context.materialize(&plan, &TestSource::default());

        assert!(matches!(
            context.resolve(&plan, &projection),
            Err(ContextError::ContextMismatch)
        ));
    }
}
