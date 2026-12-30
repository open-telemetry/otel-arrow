// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared entity models.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// An entity of the engine, such as a pipeline or a node.
///
/// `GET /api/v1/entities` returns one per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    /// Entity type, e.g. `pipeline_instance`.
    pub r#type: String,
    /// UUID v7 assigned when the entity was created.
    pub uid: String,
    /// Attributes, with keys that are not prefixed with the entity type.
    pub attributes: BTreeMap<String, Value>,
    /// Relationships to other entities.
    pub relationships: Vec<Relationship>,
}

/// A relationship from the entity that lists it to another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relationship {
    /// Relationship type, e.g. `part_of`.
    pub r#type: String,
    /// The `uid` of the related entity.
    pub uid: String,
}
