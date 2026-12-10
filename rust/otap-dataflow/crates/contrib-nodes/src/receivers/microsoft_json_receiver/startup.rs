// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Standalone endpoint-set loading, not yet invoked by receiver construction.

#![allow(dead_code)]

use super::config::Config;
use super::config_files::{read_config, resolve_config_path};
use super::error::MappingError;
use super::field_mapping::CompiledEndpoint;
use std::collections::BTreeMap;
use std::path::Path;

/// Load and compile the complete route set, or return an error without a partial set.
///
/// This performs synchronous filesystem I/O and parsing. Future runtime wiring must
/// execute it during startup preparation, outside the async event-processing path.
/// Receiver validation (including the route cap) precedes file access. Routes load
/// in sorted order; each must pass path confinement, capped reading, YAML parsing,
/// semantic compilation and the receiver/endpoint body-limit check before return.
pub(crate) fn load_endpoints(
    config: &Config,
    config_dir: &Path,
) -> Result<BTreeMap<String, CompiledEndpoint>, MappingError> {
    config
        .validate()
        .map_err(|e| MappingError::Config(e.to_string()))?;
    let mut result = BTreeMap::new();
    let mut paths: Vec<_> = config.endpoints.iter().collect();
    paths.sort_by_key(|(path, _)| *path);
    for (route, reference) in paths {
        let path =
            resolve_config_path(&reference.config_file, config_dir).map_err(MappingError::File)?;
        let yaml = read_config(&path)?;
        let endpoint = serde_yaml::from_str(&yaml)
            .map_err(|e| MappingError::Config(format!("{}: {e}", path.display())))?;
        let compiled =
            CompiledEndpoint::compile(&endpoint, Some(config_dir), &|name| std::env::var(name))?;
        if compiled
            .config
            .max_request_body_size
            .is_some_and(|limit| limit > config.max_request_body_size)
        {
            return Err(MappingError::Config(format!(
                "route {route}: endpoint body limit exceeds receiver limit"
            )));
        }
        _ = result.insert(route.clone(), compiled);
    }
    Ok(result)
}
