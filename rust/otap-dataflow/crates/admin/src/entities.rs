// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Entity endpoint.
//!
//! - GET `/api/v1/entities` - every entity as newline-delimited JSON

use crate::AppState;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream;
use otel_arrow_dfe_telemetry::attributes::AttributeValue;
use otel_arrow_dfe_telemetry::entity::{EntityRecord, Uid};
use serde::{Serialize, Serializer};
use std::sync::Arc;

/// A chunk of the response is sent once it has at least this size.
const CHUNK_SIZE: usize = 32 * 1024;

/// All the routes for entities.
pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/entities", get(list_entities))
}

async fn list_entities(State(state): State<AppState>) -> Response {
    // The registry is only locked to copy a pointer to each entity.
    entities_response(state.metrics_registry.typed_entities())
}

/// The entities are serialized while the response is sent, so it is never in memory as a
/// whole.
fn entities_response(mut entities: Vec<Arc<EntityRecord>>) -> Response {
    entities.sort_unstable_by_key(|entity| entity.key().uid());
    (
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(stream::iter(chunks(entities))),
    )
        .into_response()
}

/// Serializes one entity per line, in chunks of whole lines.
fn chunks(
    entities: Vec<Arc<EntityRecord>>,
) -> impl Iterator<Item = Result<Vec<u8>, serde_json::Error>> {
    let mut entities = entities.into_iter();
    std::iter::from_fn(move || {
        let mut chunk = Vec::new();
        while chunk.len() < CHUNK_SIZE
            && let Some(entity) = entities.next()
        {
            if let Err(error) = serde_json::to_writer(&mut chunk, &EntityLine::new(&entity)) {
                return Some(Err(error));
            }
            chunk.push(b'\n');
        }
        (!chunk.is_empty()).then_some(Ok(chunk))
    })
}

/// Serializes like [`otel_arrow_dfe_admin_types::entities::Entity`], but borrows the
/// entity and keeps its attributes in declaration order.
#[derive(Serialize)]
struct EntityLine<'a> {
    r#type: &'static str,
    uid: Uid,
    #[serde(serialize_with = "serialize_attributes")]
    attributes: &'a EntityRecord,
    #[serde(serialize_with = "serialize_relationships")]
    relationships: &'a EntityRecord,
}

impl<'a> EntityLine<'a> {
    fn new(entity: &'a EntityRecord) -> Self {
        Self {
            r#type: entity.entity_type(),
            uid: entity.key().uid(),
            attributes: entity,
            relationships: entity,
        }
    }
}

fn serialize_attributes<S: Serializer>(
    entity: &EntityRecord,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(
        entity
            .attributes()
            .map(|(key, value)| (key, PlainValue(value))),
    )
}

fn serialize_relationships<S: Serializer>(
    entity: &EntityRecord,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Relationship {
        r#type: &'static str,
        uid: Uid,
    }

    serializer.collect_seq(
        entity
            .relationships()
            .iter()
            .map(|relationship| Relationship {
                r#type: relationship.r#type.as_str(),
                uid: relationship.target.uid(),
            }),
    )
}

/// Serializes as a plain JSON value. [`AttributeValue`] itself includes the name of its
/// variant.
struct PlainValue<'a>(&'a AttributeValue);

impl Serialize for PlainValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            AttributeValue::String(value) => serializer.serialize_str(value),
            AttributeValue::Int(value) => serializer.serialize_i64(*value),
            AttributeValue::UInt(value) => serializer.serialize_u64(*value),
            AttributeValue::Double(value) => serializer.serialize_f64(*value),
            AttributeValue::Boolean(value) => serializer.serialize_bool(*value),
            AttributeValue::Map(values) => {
                serializer.collect_map(values.iter().map(|(key, value)| (key, Self(value))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use otel_arrow_dfe_admin_types::entities::Entity;
    use otel_arrow_dfe_config::node::NodeKind;
    use otel_arrow_dfe_engine::entities::{
        Core, Engine, Node, NumaNode, Pipeline, PipelineGroup, PipelineInstance,
    };
    use otel_arrow_dfe_telemetry::registry::{EntityKey, TelemetryRegistryHandle};
    use otel_arrow_dfe_telemetry_macros::entity;

    #[entity(type = "sample")]
    struct Sample {
        signed: i64,
        ratio: f64,
        active: bool,
        r#type: String,
        #[connected_to(NumaNode, Core)]
        targets: Vec<EntityKey>,
    }

    /// Scenario: entities without attributes, without relationships, with one relationship,
    /// with several and with every scalar attribute type are requested.
    /// Guarantees: the response is exactly one line of JSON per entity, in creation order,
    /// with unprefixed keys in declaration order, plain values, and uids as targets. Each
    /// line decodes to the shared type.
    #[tokio::test]
    async fn returns_one_line_of_json_per_entity() {
        let registry = TelemetryRegistryHandle::new();
        let engine = registry.register_typed_entity(Engine {}, &[]);
        let numa_node = registry.register_typed_entity(NumaNode { id: 0 }, &[]);
        let core = registry.register_typed_entity(Core { id: 3, numa_node }, &[]);
        let pipeline_group = registry.register_typed_entity(
            PipelineGroup {
                id: "default".into(),
                engine,
            },
            &[],
        );
        let pipeline = registry.register_typed_entity(
            Pipeline {
                id: "main".into(),
                pipeline_group,
            },
            &[],
        );
        let pipeline_instance = registry.register_typed_entity(
            PipelineInstance {
                deployment_generation: 2,
                pipeline,
                core,
            },
            &[],
        );
        let node = registry.register_typed_entity(
            Node {
                id: "recv".into(),
                urn: "urn:otel:receiver:otlp".into(),
                kind: NodeKind::Receiver,
                pipeline_instance,
            },
            &[],
        );
        let sample = registry.register_typed_entity(
            Sample {
                signed: -1,
                ratio: 0.5,
                active: true,
                r#type: "a \"b\"\n".into(),
                targets: vec![core, numa_node],
            },
            &[],
        );

        let response = entities_response(registry.typed_entities());

        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-ndjson"
        );
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should be complete");
        let body = std::str::from_utf8(&body).expect("body should be UTF-8");
        let [
            engine,
            numa_node,
            core,
            pipeline_group,
            pipeline,
            pipeline_instance,
            node,
            sample,
        ] = [
            engine,
            numa_node,
            core,
            pipeline_group,
            pipeline,
            pipeline_instance,
            node,
            sample,
        ]
        .map(|key| key.uid());
        let expected = [
            format!(r#"{{"type":"engine","uid":"{engine}","attributes":{{}},"relationships":[]}}"#),
            format!(
                r#"{{"type":"numa_node","uid":"{numa_node}","attributes":{{"id":0}},"relationships":[]}}"#
            ),
            format!(
                r#"{{"type":"core","uid":"{core}","attributes":{{"id":3}},"relationships":[{{"type":"part_of","uid":"{numa_node}"}}]}}"#
            ),
            format!(
                r#"{{"type":"pipeline_group","uid":"{pipeline_group}","attributes":{{"id":"default"}},"relationships":[{{"type":"part_of","uid":"{engine}"}}]}}"#
            ),
            format!(
                r#"{{"type":"pipeline","uid":"{pipeline}","attributes":{{"id":"main"}},"relationships":[{{"type":"part_of","uid":"{pipeline_group}"}}]}}"#
            ),
            format!(
                r#"{{"type":"pipeline_instance","uid":"{pipeline_instance}","attributes":{{"deployment_generation":2}},"relationships":[{{"type":"part_of","uid":"{pipeline}"}},{{"type":"runs_on","uid":"{core}"}}]}}"#
            ),
            format!(
                r#"{{"type":"node","uid":"{node}","attributes":{{"id":"recv","urn":"urn:otel:receiver:otlp","kind":"receiver"}},"relationships":[{{"type":"part_of","uid":"{pipeline_instance}"}}]}}"#
            ),
            format!(
                r#"{{"type":"sample","uid":"{sample}","attributes":{{"signed":-1,"ratio":0.5,"active":true,"type":"a \"b\"\n"}},"relationships":[{{"type":"connected_to","uid":"{core}"}},{{"type":"connected_to","uid":"{numa_node}"}}]}}"#
            ),
        ];
        assert_eq!(body, expected.map(|line| line + "\n").concat());
        for line in body.lines() {
            let _: Entity = serde_json::from_str(line).expect("line should decode");
        }
    }

    /// Scenario: the entities do not fit into one chunk.
    /// Guarantees: the response is split into chunks of limited size that end with a complete
    /// line, and no entity is lost or repeated.
    #[test]
    fn splits_the_response_into_chunks_of_whole_lines() {
        let registry = TelemetryRegistryHandle::new();
        let count: u32 = 1_000;
        for id in 0..count {
            let _ = registry.register_typed_entity(NumaNode { id }, &[]);
        }

        let chunks: Vec<_> = chunks(registry.typed_entities())
            .collect::<Result<_, _>>()
            .expect("entities should serialize");

        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() < CHUNK_SIZE + 1024);
            assert_eq!(chunk.last(), Some(&b'\n'));
        }
        let mut ids: Vec<_> = serde_json::Deserializer::from_slice(&chunks.concat())
            .into_iter::<Entity>()
            .map(|entity| entity.expect("line should decode").attributes["id"].as_u64())
            .collect();
        ids.sort_unstable();
        assert!(ids.into_iter().eq((0..u64::from(count)).map(Some)));
    }
}
