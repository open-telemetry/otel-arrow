// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Receiver-local configuration file confinement and capped UTF-8 reads.

use super::data_limits::CONFIG_FILE_BYTES;
use super::error::MappingError;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Read capped UTF-8 configuration text before endpoint or filter parsing.
pub(crate) fn read_config(path: &Path) -> Result<String, MappingError> {
    let file = std::fs::File::open(path)
        .map_err(|e| MappingError::File(format!("{}: {e}", path.display())))?;
    let mut bytes = Vec::new();
    _ = file
        .take((CONFIG_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| MappingError::File(format!("{}: {e}", path.display())))?;
    if bytes.len() > CONFIG_FILE_BYTES {
        return Err(MappingError::Limit("configuration file bytes"));
    }
    String::from_utf8(bytes).map_err(|e| MappingError::File(format!("{}: {e}", path.display())))
}

/// Resolve an existing relative file within the canonical configuration directory.
/// Parent traversal, absolute paths and links escaping that directory are rejected.
pub(crate) fn resolve_config_path(file_path: &str, config_dir: &Path) -> Result<PathBuf, String> {
    let requested = Path::new(file_path);
    if requested.components().any(|component| {
        matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    }) {
        return Err(format!(
            "configuration path '{file_path}' must be relative to the config directory without '..' components"
        ));
    }

    let base = config_dir.canonicalize().map_err(|error| {
        format!(
            "failed to resolve config directory {}: {error}",
            config_dir.display()
        )
    })?;
    let resolved = base
        .join(requested)
        .canonicalize()
        .map_err(|error| format!("failed to resolve configuration file '{file_path}': {error}"))?;
    if !resolved.starts_with(&base) {
        return Err(format!(
            "configuration path '{file_path}' escapes config directory {}",
            config_dir.display()
        ));
    }
    Ok(resolved)
}
