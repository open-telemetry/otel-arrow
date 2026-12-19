// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Edit bindings for processors that form output context from input context,
//! and production bindings for receivers that form context from produced values.

use super::materialization::SharedRandomness;
use super::{
    ContextAction, ContextDomain, ContextError, ContextLayoutIdentity, ContextMaterializationPlan,
    Metadata,
};
use otel_arrow_dfe_config::context::ContextEntryName;
use otel_arrow_dfe_config::context::transport_headers::{
    TransportHeader, TransportHeaders, ValueKind,
};
use otel_arrow_dfe_config::error::Error;

/// Handle for one entry an edit binding adds, valid only with the issuing binding.
#[derive(Debug, Clone)]
pub struct EditEntry {
    /// Identity of the issuing binding.
    binding: ContextLayoutIdentity,
    /// Position in the binding's sorted entry list.
    index: usize,
}

/// One value supplied for an added entry.
#[derive(Debug, Clone)]
pub struct EditValue<'a> {
    /// Handle issued by the node's edit binding.
    pub entry: &'a EditEntry,
    /// Text or binary representation.
    pub kind: ValueKind,
    /// Raw value bytes, moved into the output header without a copy.
    pub bytes: Box<[u8]>,
}

/// Compiled 1:1 edit for a processor that declares `Edits`.
///
/// Each added header replaces the input's headers of the same name, compared
/// ASCII case-insensitively. Composites in the pipeline's materialization plan
/// that read an added header are re-formed from the output's headers; other
/// composites keep their snapshots.
#[derive(Debug, Clone)]
pub struct EditBinding {
    /// Identity shared by the handles this binding issues.
    identity: ContextLayoutIdentity,
    /// Added transport-header entries, sorted and unique.
    added: Box<[ContextEntryName]>,
    /// Composites that read an added header, re-formed by each edit; empty
    /// when no composite depends on the edit.
    dependents: ContextMaterializationPlan,
}

impl EditBinding {
    /// Compiles an edit from declared actions, rejecting duplicate entries.
    ///
    /// `materialization` is the pipeline's plan; the composites in it that
    /// read an added header are re-formed by each edit.
    pub(super) fn compile(
        actions: &[ContextAction],
        materialization: &ContextMaterializationPlan,
    ) -> Result<Self, Error> {
        let added = actions
            .iter()
            .map(|action| match action {
                ContextAction::Add { entry } => entry.clone(),
            })
            .collect();
        let mut binding = Self::from_entries(added, "added")?;
        binding.dependents = materialization.reading_transport_headers(&binding.added)?;
        Ok(binding)
    }

    /// Builds a binding over `entries`, rejecting duplicates; `verb` names
    /// how the declaring node supplies them, for the error message. The
    /// binding re-forms no composites.
    fn from_entries(mut added: Vec<ContextEntryName>, verb: &str) -> Result<Self, Error> {
        added.sort();
        if let Some(pair) = added.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(Error::InvalidUserConfig {
                error: format!("context entry `{}` is {verb} more than once", pair[0]),
            });
        }
        Ok(Self {
            identity: ContextLayoutIdentity::default(),
            added: added.into_boxed_slice(),
            dependents: ContextMaterializationPlan::default(),
        })
    }

    /// Returns the handle for an entry this node declared it adds.
    pub fn entry(&self, entry: &ContextEntryName) -> Result<EditEntry, Error> {
        let undeclared = || Error::UndeclaredContextEntry {
            domain: ContextDomain::TransportHeader,
            entry: entry.clone(),
        };
        let index = self.added.binary_search(entry).map_err(|_| undeclared())?;
        Ok(EditEntry {
            binding: self.identity.clone(),
            index,
        })
    }

    /// Starts forming the outputs of one input context.
    ///
    /// Every output the session forms starts from `input`, and composites
    /// the edit makes present share their random values across those outputs.
    /// Begin one session per input.
    #[must_use]
    pub fn begin(&self, input: Metadata) -> EditSession<'_> {
        EditSession {
            binding: self,
            input,
            randomness: SharedRandomness::default(),
        }
    }

    /// Forms one output from `input`, drawing random values for composites
    /// it makes present from `randomness`.
    fn form<'a>(
        &self,
        mut input: Metadata,
        values: impl IntoIterator<Item = EditValue<'a>>,
        randomness: &mut SharedRandomness,
    ) -> Result<Metadata, ContextError> {
        let mut values = values.into_iter().peekable();
        if values.peek().is_none() {
            return Ok(input);
        }
        let added = values
            .map(|value| {
                let name = self.name_of(value.entry)?;
                Ok(TransportHeader::new(name.clone(), value.kind, value.bytes))
            })
            .collect::<Result<Vec<_>, ContextError>>()?;
        let mut headers = input.take_transport_headers().unwrap_or_default();
        let replaced = |name: &str| {
            added
                .iter()
                .any(|header| header.name.as_str().eq_ignore_ascii_case(name))
        };
        if headers.iter().any(|header| replaced(header.name.as_str())) {
            let mut kept = TransportHeaders::with_capacity(headers.len() + added.len());
            for header in headers
                .iter()
                .filter(|header| !replaced(header.name.as_str()))
            {
                kept.push(TransportHeader::from(header));
            }
            headers = kept;
        }
        for header in added {
            headers.push(header);
        }
        input.set_transport_headers(headers);
        if !self.dependents.is_empty() {
            input.reform_context(&self.dependents, randomness);
        }
        Ok(input)
    }

    /// Returns the entry name for a handle, failing when another binding issued it.
    fn name_of(&self, entry: &EditEntry) -> Result<&ContextEntryName, ContextError> {
        if !entry.binding.matches(&self.identity) {
            return Err(ContextError::ContextMismatch);
        }
        self.added
            .get(entry.index)
            .ok_or(ContextError::ContextMismatch)
    }
}

/// Forms the outputs of one input context with an [`EditBinding`].
#[derive(Debug)]
pub struct EditSession<'a> {
    /// Binding that issued the handles this session accepts.
    binding: &'a EditBinding,
    /// Input context each output starts from.
    input: Metadata,
    /// Random values shared by the outputs of this input.
    randomness: SharedRandomness,
}

impl EditSession<'_> {
    /// Returns a new output context: the input with `values` as transport
    /// headers, in order, replacing any input headers with the same names
    /// (compared ASCII case-insensitively), and with dependent composites
    /// re-formed. Without values, the output equals the input.
    pub fn form<'a>(
        &mut self,
        values: impl IntoIterator<Item = EditValue<'a>>,
    ) -> Result<Metadata, ContextError> {
        self.binding
            .form(self.input.clone(), values, &mut self.randomness)
    }
}

/// Compiled formation for a receiver that declares `Produces`: each context is
/// formed whole from the produced values, then composites are materialized.
#[derive(Debug, Clone)]
pub struct ProductionBinding {
    /// Produced transport-header entries, applied to an empty input.
    produced: EditBinding,
    /// Composites materialized after the produced values are set, since a
    /// produced entry can complete a composite.
    materialization: ContextMaterializationPlan,
}

impl ProductionBinding {
    /// Compiles a production from declared entries, rejecting duplicates.
    pub(super) fn compile(
        entries: &[ContextEntryName],
        materialization: ContextMaterializationPlan,
    ) -> Result<Self, Error> {
        Ok(Self {
            produced: EditBinding::from_entries(entries.to_vec(), "produced")?,
            materialization,
        })
    }

    /// Returns the handle for an entry this receiver declared it produces.
    pub fn entry(&self, entry: &ContextEntryName) -> Result<EditEntry, Error> {
        self.produced.entry(entry)
    }

    /// Returns a new context holding the produced values as transport headers,
    /// in order, with composites materialized.
    pub fn form<'a>(
        &self,
        values: impl IntoIterator<Item = EditValue<'a>>,
    ) -> Result<Metadata, ContextError> {
        let mut metadata = self.produced.form(
            Metadata::default(),
            values,
            &mut SharedRandomness::default(),
        )?;
        metadata.materialize_context(&self.materialization);
        Ok(metadata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::auth::AuthorizedIdentity;
    use crate::pdata_context::{
        ContextMaterializationPlan, MaterializedContext, MaterializedContextEntry,
    };
    use otel_arrow_dfe_config::context::authorized_identity::AuthorizedIdentityPolicy;
    use otel_arrow_dfe_config::context::policy::{
        ContextEntryDeclaration, ContextEntryDefinition, ContextEntryPart, ContextRandomnessKind,
    };
    use std::net::SocketAddr;

    fn name(value: &str) -> ContextEntryName {
        value.try_into().expect("valid context name")
    }

    fn peer(value: &str) -> SocketAddr {
        value.parse().expect("peer address")
    }

    /// Compiles a plan for composite `request` built from the `tenant` header and a constant.
    fn request_plan() -> ContextMaterializationPlan {
        ContextMaterializationPlan::compile(&[ContextEntryDeclaration {
            name: name("request"),
            definition: ContextEntryDefinition(vec![
                ContextEntryPart::TransportHeader {
                    name: name("tenant"),
                    store_as: None,
                },
                ContextEntryPart::Constant {
                    name: name("route"),
                    value: "fixed".to_owned(),
                },
            ]),
        }])
        .expect("materialization plan")
    }

    /// Builds metadata carrying every field: headers, identity, peer, and a composite.
    fn populated_metadata(peer_addr: Option<SocketAddr>) -> Metadata {
        let identity_policy: AuthorizedIdentityPolicy =
            serde_json::from_value(serde_json::json!([{"claim": "sub", "store_as": "subject"}]))
                .expect("identity policy");
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::captured(
            name("tenant"),
            "X-Tenant",
            true,
            ValueKind::Text,
            *b"acme",
        ));
        let mut metadata = Metadata::default();
        metadata.set_transport_headers(headers);
        metadata.capture_authorized_identity(
            &identity_policy,
            &AuthorizedIdentity::new().with_subject("reader"),
        );
        if let Some(peer_addr) = peer_addr {
            metadata.set_peer_addr(peer_addr);
        }
        metadata.materialize_context(&request_plan());
        assert!(metadata.materialized_context().is_some());
        metadata
    }

    /// Compiles an edit that only adds `adds`, in order, with no composites to re-form.
    fn edit(adds: &[ContextEntryName]) -> EditBinding {
        edit_with_plan(adds, &ContextMaterializationPlan::default())
    }

    /// Compiles an edit that only adds `adds`, in order, in a pipeline materializing `plan`.
    fn edit_with_plan(adds: &[ContextEntryName], plan: &ContextMaterializationPlan) -> EditBinding {
        let actions = adds.iter().cloned().map(add).collect::<Vec<_>>();
        EditBinding::compile(&actions, plan).expect("edit compiles")
    }

    fn add(entry: ContextEntryName) -> ContextAction {
        ContextAction::Add { entry }
    }

    /// Forms one output from `input` in a fresh session.
    fn form<'a>(
        binding: &EditBinding,
        input: Metadata,
        values: impl IntoIterator<Item = EditValue<'a>>,
    ) -> Result<Metadata, ContextError> {
        binding.begin(input).form(values)
    }

    /// Returns a text value for `entry`.
    fn text<'a>(entry: &'a EditEntry, value: &str) -> EditValue<'a> {
        EditValue {
            entry,
            kind: ValueKind::Text,
            bytes: value.as_bytes().into(),
        }
    }

    /// Returns each transport header as its stored name and text value, in order.
    fn header_texts(metadata: &Metadata) -> Vec<(String, String)> {
        metadata
            .transport_headers()
            .map(|headers| {
                headers
                    .iter()
                    .map(|header| {
                        (
                            header.name.as_str().to_owned(),
                            header.value_as_str().expect("text header").to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns the composite `entry` when present.
    fn composite<'a>(metadata: &'a Metadata, entry: &str) -> Option<&'a MaterializedContextEntry> {
        metadata.materialized_context()?.entry(&name(entry))
    }

    /// Returns the comma-joined text values of `member` in the present composite `entry`.
    fn member_text(metadata: &Metadata, entry: &str, member: &str) -> String {
        composite(metadata, entry)
            .expect("composite is present")
            .member(&name(member))
            .expect("member is present")
            .values()
            .values()
            .iter()
            .map(|value| value.as_str().expect("text value"))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Compiles a pipeline plan with composites that read the `partition` header and one that
    /// does not:
    /// - `gated`: present only while some `partition` value is `0`.
    /// - `request`: reads only the `tenant` header.
    /// - `shard`: reads `tenant`, `Partition` (differently cased), the `subject` identity claim,
    ///   and a generated `id`.
    fn shard_plan() -> ContextMaterializationPlan {
        ContextMaterializationPlan::compile(&[
            ContextEntryDeclaration {
                name: name("gated"),
                definition: ContextEntryDefinition(vec![
                    ContextEntryPart::TransportHeaderMatch {
                        name: name("partition"),
                        value: "0".to_owned(),
                    },
                    ContextEntryPart::Constant {
                        name: name("route"),
                        value: "zero".to_owned(),
                    },
                ]),
            },
            ContextEntryDeclaration {
                name: name("request"),
                definition: ContextEntryDefinition(vec![
                    ContextEntryPart::TransportHeader {
                        name: name("tenant"),
                        store_as: None,
                    },
                    ContextEntryPart::Constant {
                        name: name("route"),
                        value: "fixed".to_owned(),
                    },
                ]),
            },
            ContextEntryDeclaration {
                name: name("shard"),
                definition: ContextEntryDefinition(vec![
                    ContextEntryPart::TransportHeader {
                        name: name("tenant"),
                        store_as: None,
                    },
                    ContextEntryPart::TransportHeader {
                        name: name("Partition"),
                        store_as: Some(name("partition")),
                    },
                    ContextEntryPart::AuthorizedIdentity {
                        name: name("subject"),
                        store_as: None,
                    },
                    ContextEntryPart::Randomness {
                        name: name("id"),
                        value: ContextRandomnessKind::Uuid7,
                    },
                ]),
            },
        ])
        .expect("materialization plan")
    }

    /// Builds a received context materialized against [`shard_plan`]: identity `subject`,
    /// headers `tenant: acme` and, when given, a captured `Partition` header.
    fn shard_input(partition: Option<&str>) -> Metadata {
        let mut metadata = populated_metadata(None);
        if let Some(partition) = partition {
            let mut headers = metadata.take_transport_headers().expect("tenant header");
            headers.push(TransportHeader::captured(
                name("Partition"),
                "Partition",
                true,
                ValueKind::Text,
                partition.as_bytes(),
            ));
            metadata.set_transport_headers(headers);
        }
        metadata.materialize_context(&shard_plan());
        metadata
    }

    /// Appends `values` as transport headers to a clone of `input`.
    fn partition_header_update(
        input: &Metadata,
        values: &[(&ContextEntryName, ValueKind, &[u8])],
    ) -> Metadata {
        let mut output = input.clone();
        let mut headers = output.take_transport_headers().unwrap_or_default();
        for (name, kind, bytes) in values {
            headers.push(TransportHeader::new((*name).clone(), *kind, *bytes));
        }
        output.set_transport_headers(headers);
        output
    }

    /// Scenario: an edit adds text and binary values for headers the input lacks, to empty and
    /// populated inputs, in a pipeline whose only composite reads another header.
    /// Guarantees: output equals the input with the headers appended, retaining identity, peer,
    /// and composite snapshots, because an edit with no dependent composites re-forms nothing.
    #[test]
    fn edit_matches_partition_header_update() {
        let partition = name("partition");
        let shard = name("shard");
        let binding = edit_with_plan(&[partition.clone(), shard.clone()], &request_plan());
        assert!(binding.dependents.is_empty());
        let partition_entry = binding.entry(&partition).expect("partition handle");
        let shard_entry = binding.entry(&shard).expect("shard handle");

        for input in [
            Metadata::default(),
            populated_metadata(None),
            populated_metadata(Some(peer("10.0.0.1:1"))),
        ] {
            let actual = form(
                &binding,
                input.clone(),
                [EditValue {
                    entry: &partition_entry,
                    kind: ValueKind::Text,
                    bytes: b"0".as_slice().into(),
                }],
            )
            .expect("edit forms");
            let expected =
                partition_header_update(&input, &[(&partition, ValueKind::Text, b"0".as_slice())]);
            assert_eq!(actual, expected);
            let headers = actual.transport_headers().expect("added header");
            let header = headers
                .find_by_name("partition")
                .next()
                .expect("partition header");
            assert_eq!(header.value.value_kind, ValueKind::Text);
            assert_eq!(header.value.bytes, b"0");
            assert_eq!(header.wire_name(), "partition");

            let actual = form(
                &binding,
                input.clone(),
                [
                    EditValue {
                        entry: &partition_entry,
                        kind: ValueKind::Binary,
                        bytes: 514i64.to_le_bytes().into(),
                    },
                    EditValue {
                        entry: &shard_entry,
                        kind: ValueKind::Text,
                        bytes: b"east".as_slice().into(),
                    },
                ],
            )
            .expect("edit forms");
            let expected = partition_header_update(
                &input,
                &[
                    (
                        &partition,
                        ValueKind::Binary,
                        514i64.to_le_bytes().as_slice(),
                    ),
                    (&shard, ValueKind::Text, b"east".as_slice()),
                ],
            );
            assert_eq!(actual, expected);
        }
    }

    /// Scenario: an edit is formed without any added values.
    /// Guarantees: the output equals the input, including absent transport headers.
    #[test]
    fn edit_without_values_preserves_input() {
        let binding = edit(&[name("partition")]);
        for input in [
            Metadata::default(),
            populated_metadata(Some(peer("10.0.0.1:1"))),
        ] {
            assert_eq!(form(&binding, input.clone(), []), Ok(input));
        }
    }

    /// Scenario: a construction-time lookup names an undeclared transport header.
    /// Guarantees: it fails with UndeclaredContextEntry naming the transport-header domain and entry instead of issuing a handle.
    #[test]
    fn edit_entry_lookup_rejects_undeclared_entries() {
        let binding = edit(&[name("partition")]);
        let Err(Error::UndeclaredContextEntry { domain, entry }) = binding.entry(&name("other"))
        else {
            panic!("`other` is not a declared added entry");
        };
        assert_eq!(
            (domain, entry),
            (ContextDomain::TransportHeader, name("other"))
        );
    }

    /// Scenario: a node supplies a handle issued by another binding, including one compiled from identical entries.
    /// Guarantees: form fails with ContextMismatch instead of writing this binding's entry, while a clone accepts the original's handles and forms the same output.
    #[test]
    fn edit_rejects_mismatched_handles() {
        let partition = name("partition");
        let binding = edit(std::slice::from_ref(&partition));
        fn value(entry: &EditEntry) -> EditValue<'_> {
            EditValue {
                entry,
                kind: ValueKind::Text,
                bytes: b"0".as_slice().into(),
            }
        }
        for other in [
            edit(&[name("tenant")]),
            edit(std::slice::from_ref(&partition)),
        ] {
            let mismatched = other.entry(&other.added[0]).expect("other handle");
            assert_eq!(
                form(&binding, Metadata::default(), [value(&mismatched)]),
                Err(ContextError::ContextMismatch)
            );
        }

        let own = binding.entry(&partition).expect("own handle");
        let clone = binding.clone();
        assert_eq!(
            form(&clone, Metadata::default(), [value(&own)]),
            form(&binding, Metadata::default(), [value(&own)])
        );
        assert!(form(&binding, Metadata::default(), [value(&own)]).is_ok());
    }

    /// Scenario: an edit declares the same Add entry twice.
    /// Guarantees: compilation fails naming the entry instead of silently collapsing the actions.
    #[test]
    fn duplicate_adds_are_rejected_at_compilation() {
        let actions = [add(name("partition")), add(name("partition"))];
        let message = EditBinding::compile(&actions, &ContextMaterializationPlan::default())
            .expect_err("duplicate add is rejected")
            .to_string();
        assert!(
            message.contains("`partition` is added more than once"),
            "{message}"
        );
    }

    /// Scenario: the input carries a captured `Partition` header and `tenant`; an edit adds
    /// lowercase `partition` once with one value and once with two values.
    /// Guarantees: every input `Partition` value is dropped (names compare ASCII
    /// case-insensitively), each value the edit supplies is kept in order, and `tenant` is
    /// untouched.
    #[test]
    fn edit_replaces_same_named_headers() {
        let partition = name("partition");
        let binding = edit(std::slice::from_ref(&partition));
        let entry = binding.entry(&partition).expect("partition handle");
        let input = shard_input(Some("7"));
        assert_eq!(
            header_texts(&input),
            [("tenant", "acme"), ("Partition", "7")].map(|(n, v)| (n.into(), v.into()))
        );

        let output = form(&binding, input.clone(), [text(&entry, "0")]).expect("edit forms");
        assert_eq!(
            header_texts(&output),
            [("tenant", "acme"), ("partition", "0")].map(|(n, v)| (n.into(), v.into()))
        );

        let output =
            form(&binding, input, [text(&entry, "0"), text(&entry, "1")]).expect("edit forms");
        assert_eq!(
            header_texts(&output),
            [("tenant", "acme"), ("partition", "0"), ("partition", "1")]
                .map(|(n, v)| (n.into(), v.into()))
        );
    }

    /// Scenario: an edit with no dependent composites replaces the `Partition` header of an input
    /// whose `shard`, `gated`, and `request` composites read the old value.
    /// Guarantees: the output's composites equal the input's snapshots, so replacing a header
    /// alone never re-forms composites.
    #[test]
    fn edit_without_dependents_keeps_composite_snapshots() {
        let partition = name("partition");
        let binding = edit(std::slice::from_ref(&partition));
        let entry = binding.entry(&partition).expect("partition handle");
        let input = shard_input(Some("0"));
        assert!(composite(&input, "gated").is_some());

        let output = form(&binding, input.clone(), [text(&entry, "1")]).expect("edit forms");
        assert_eq!(
            output
                .materialized_context()
                .map(MaterializedContext::entries),
            input
                .materialized_context()
                .map(MaterializedContext::entries)
        );
    }

    /// Scenario: in a pipeline materializing `shard`, `gated`, and `request`, an edit adds
    /// `partition: 0` to an input without that header, where `shard` and `gated` are absent.
    /// Guarantees: `shard` becomes present with the added value, the stored `tenant` header,
    /// the stored identity claim, and a generated `id`; `gated` becomes present; `request`,
    /// which does not read `partition`, keeps its snapshot.
    #[test]
    fn edit_makes_dependent_composites_present() {
        let partition = name("partition");
        let binding = edit_with_plan(std::slice::from_ref(&partition), &shard_plan());
        let entry = binding.entry(&partition).expect("partition handle");
        let input = shard_input(None);
        assert!(composite(&input, "shard").is_none());
        assert!(composite(&input, "gated").is_none());

        let output = form(&binding, input.clone(), [text(&entry, "0")]).expect("edit forms");
        assert_eq!(member_text(&output, "shard", "partition"), "0");
        assert_eq!(member_text(&output, "shard", "tenant"), "acme");
        assert_eq!(member_text(&output, "shard", "subject"), "reader");
        assert!(!member_text(&output, "shard", "id").is_empty());
        assert_eq!(member_text(&output, "gated", "route"), "zero");
        assert_eq!(composite(&output, "request"), composite(&input, "request"));
    }

    /// Scenario: an edit replaces `Partition: 0` with `partition: 1` on an input where `shard`
    /// is present with a generated `id`.
    /// Guarantees: `shard` reads only the edit's value and keeps the input's `id`, so a present
    /// composite is updated rather than regenerated.
    #[test]
    fn edit_updates_present_composites_keeping_random_values() {
        let partition = name("partition");
        let binding = edit_with_plan(std::slice::from_ref(&partition), &shard_plan());
        let entry = binding.entry(&partition).expect("partition handle");
        let input = shard_input(Some("0"));
        assert_eq!(member_text(&input, "shard", "partition"), "0");

        let output = form(&binding, input.clone(), [text(&entry, "1")]).expect("edit forms");
        assert_eq!(member_text(&output, "shard", "partition"), "1");
        assert_eq!(member_text(&output, "shard", "tenant"), "acme");
        assert_eq!(
            member_text(&output, "shard", "id"),
            member_text(&input, "shard", "id")
        );
    }

    /// Scenario: an edit replaces `Partition: 0` with `partition: 1` on an input where `gated`,
    /// which requires a `partition` value of `0`, is present.
    /// Guarantees: `gated` is absent from the output, as a receiver would decide from the
    /// output's headers.
    #[test]
    fn edit_removes_composites_whose_gate_fails() {
        let partition = name("partition");
        let binding = edit_with_plan(std::slice::from_ref(&partition), &shard_plan());
        let entry = binding.entry(&partition).expect("partition handle");
        let input = shard_input(Some("0"));
        assert!(composite(&input, "gated").is_some());

        let output = form(&binding, input, [text(&entry, "1")]).expect("edit forms");
        assert!(composite(&output, "gated").is_none());
        assert!(composite(&output, "shard").is_some());
    }

    /// Scenario: one session forms two outputs that make `shard` present, and a second session
    /// over the same input forms another.
    /// Guarantees: outputs of one session share `shard`'s generated `id` while outputs of
    /// different sessions (different inputs) do not.
    #[test]
    fn session_shares_random_values_across_outputs() {
        let partition = name("partition");
        let binding = edit_with_plan(std::slice::from_ref(&partition), &shard_plan());
        let entry = binding.entry(&partition).expect("partition handle");
        let input = shard_input(None);

        let mut session = binding.begin(input.clone());
        let first = session.form([text(&entry, "0")]).expect("edit forms");
        let second = session.form([text(&entry, "1")]).expect("edit forms");
        assert_eq!(member_text(&second, "shard", "partition"), "1");
        assert_eq!(
            member_text(&first, "shard", "id"),
            member_text(&second, "shard", "id")
        );

        let other = form(&binding, input, [text(&entry, "0")]).expect("edit forms");
        assert_ne!(
            member_text(&first, "shard", "id"),
            member_text(&other, "shard", "id")
        );
    }

    /// Scenario: a production declares `tenant`, which a composite needs, and forms a context from it.
    /// Guarantees: the formed context holds the produced header and the composite it completes, exactly
    /// as if the header had been set and then the plan applied.
    #[test]
    fn production_materializes_composites_completed_by_produced_values() {
        let tenant = name("tenant");
        let binding = ProductionBinding::compile(std::slice::from_ref(&tenant), request_plan())
            .expect("production compiles");
        let entry = binding.entry(&tenant).expect("tenant handle");

        let actual = binding
            .form([EditValue {
                entry: &entry,
                kind: ValueKind::Text,
                bytes: b"acme".as_slice().into(),
            }])
            .expect("production forms");

        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::new(tenant, ValueKind::Text, *b"acme"));
        let mut expected = Metadata::default();
        expected.set_transport_headers(headers);
        expected.materialize_context(&request_plan());
        assert!(expected.materialized_context().is_some());
        assert_eq!(actual, expected);
    }

    /// Scenario: a receiver declares an empty production list and forms a context with no values.
    /// Guarantees: the context is still materialized against the plan, so the declaration is not
    /// conditional on having produced entries.
    #[test]
    fn empty_production_still_materializes() {
        let binding =
            ProductionBinding::compile(&[], request_plan()).expect("empty production compiles");
        let actual = binding.form([]).expect("production forms");
        let mut expected = Metadata::default();
        expected.materialize_context(&request_plan());
        assert_eq!(actual, expected);
    }

    /// Scenario: a production lists the same entry twice.
    /// Guarantees: compilation fails naming the entry as produced twice, rather than producing
    /// an ambiguous handle.
    #[test]
    fn production_rejects_duplicate_entries() {
        let tenant = name("tenant");
        let Err(error) = ProductionBinding::compile(&[tenant.clone(), tenant], request_plan())
        else {
            panic!("duplicate produced entries must be rejected");
        };
        let message = error.to_string();
        assert!(
            message.contains("`tenant` is produced more than once"),
            "{message}"
        );
    }
}
