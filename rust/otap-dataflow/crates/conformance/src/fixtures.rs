// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Fixtures describe the component configuration and its observable effect.
mod prepare;

use anyhow::{Context, Result, ensure};
use minijinja::{Environment, UndefinedBehavior};
use otel_arrow_dfe_conformance_model::Operation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub use otel_arrow_dfe_conformance_model::Service;

/// Deploy the shared recipe with typed observation and file preparation steps.
pub(super) type Fixture = otel_arrow_dfe_conformance_model::Fixture<Probe, prepare::Prepare>;

/// How the fixture wires its subject into the pipeline and verifies the result.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Probe {
    /// Use the inputs, peer nodes and expected output specified in YAML.
    PipelineNode(Box<super::pipeline_node::PipelineNodeProbe>),
    /// Exercise a receiver's authorization binding with accepted and denied requests.
    OtlpAuthorization,
    /// Find the marker in the active exporter's file and check the retired outputs.
    JsonlFile {
        connections: Vec<Value>,
        expect: ByOperation<FileCheck>,
    },
    /// Inspect the header on a captured export as the extension binding changes.
    OtlpHttpHeader(Box<HeaderProbe>),
}

/// Required observations for each step of the shared rollout sequence.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByOperation<T> {
    add: T,
    change: T,
    remove: T,
}

impl<T> ByOperation<T> {
    pub fn at(&self, operation: Operation) -> &T {
        match operation {
            Operation::Add => &self.add,
            Operation::Change => &self.change,
            Operation::Remove => &self.remove,
        }
    }
}

/// A text field must equal the declared value or disappear from the marked record.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum ExpectedText {
    Absent,
    #[serde(untagged)]
    Equals {
        equals: String,
    },
}

impl ExpectedText {
    pub fn value(&self) -> Option<&str> {
        match self {
            Self::Absent => None,
            Self::Equals { equals } => Some(equals),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCheck {
    pub delivers_to: String,
    pub absent_from: Vec<String>,
}

/// The exporter consuming the extension and the header expected on a marked export.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderProbe {
    consumer: Value,
    pub header: String,
    pub expect: ByOperation<ExpectedText>,
}

impl HeaderProbe {
    /// Use the same capture exporter across all stages. Drop only the binding to
    /// the subject when checking the baseline before installation or after removal.
    pub fn consumer(&self, url: &str, installed: bool) -> Result<Value> {
        let mut node = rendered(&self.consumer, minijinja::context!(http_url => url))?;
        let bindings = node["capabilities"]
            .as_object_mut()
            .context("consumer requires capabilities")?;
        ensure!(
            bindings.values().any(|v| v == "subject"),
            "consumer must bind the subject extension"
        );
        if !installed {
            bindings.retain(|_, extension| extension != "subject");
        }
        Ok(node)
    }
}

impl Probe {
    pub fn role(&self) -> &str {
        match self {
            Self::PipelineNode(probe) => &probe.role,
            Self::JsonlFile { .. } => "exporter",
            Self::OtlpHttpHeader(_) | Self::OtlpAuthorization => "extension",
        }
    }
}

/// Index the embedded fixtures by full component URN. Each URN has one rollout recipe.
pub fn catalog() -> Result<BTreeMap<String, Fixture>> {
    Fixture::index(include_bytes!("../fixtures/fixtures.yaml"))
}

fn template_environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    // A final newline can be the record delimiter in a prepared input file.
    env.set_keep_trailing_newline(true);
    env
}

pub(super) fn render_text(template: &str, vars: &minijinja::Value) -> Result<String> {
    Ok(template_environment().render_str(template, vars)?)
}

/// Substitute variables in string values, preserving other JSON types. Unknown variables fail the fixture.
pub fn rendered(template: &Value, vars: impl Serialize) -> Result<Value> {
    fn render(env: &Environment<'_>, value: &mut Value, vars: &impl Serialize) -> Result<()> {
        match value {
            Value::String(s) => *s = env.render_str(s, vars)?,
            Value::Array(values) => {
                for value in values {
                    render(env, value, vars)?;
                }
            }
            Value::Object(map) => {
                for value in map.values_mut() {
                    render(env, value, vars)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let env = template_environment();
    let mut value = template.clone();
    render(&env, &mut value, &vars)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Scenario: the filelog receiver switches to a different input file on change.
    /// Guarantees: both paths contain the expected complete line, including the framing delimiter.
    #[test]
    fn filelog_prepares_a_complete_record_per_phase() -> Result<()> {
        let catalog = catalog()?;
        let fixture = &catalog["urn:otel:receiver:filelog"];
        assert!(fixture.services.contains(&Service::StateDirectory));
        assert_eq!(
            fixture.requires,
            std::collections::BTreeSet::from(["linux".to_owned()])
        );
        let dir = tempfile::tempdir()?;
        for phase in ["add", "change"] {
            let vars = minijinja::context!(dir => dir.path(), phase);
            fixture.prepare.install(&dir.path().join(phase), &vars)?;
            let config = rendered(fixture.template(phase == "change"), &vars)?;
            let path = config["include"][0].as_str().unwrap();
            assert_eq!(
                std::fs::read_to_string(path)?,
                format!("fixture-{phase}-record\n")
            );
        }
        Ok(())
    }

    /// Scenario: load every catalog entry, including fixtures unavailable on this host.
    /// Guarantees: URNs are unique and each probe targets the declared component role.
    #[test]
    fn catalog_roles_match_urns() {
        for (urn, fixture) in catalog().expect("parse the YAML catalog") {
            assert_eq!(urn.split(':').nth(2), Some(fixture.probe.role()), "{urn}");
        }
    }

    /// Scenario: Render every add/change stage without assuming that the factory is linked.
    /// Guarantees: Assets, peer routes, templates and extension bindings work on every build.
    #[test]
    fn renders_the_entire_catalog() -> Result<()> {
        for (urn, fixture) in catalog()? {
            let dir = tempfile::tempdir()?;
            for (change, phase) in [(false, "add"), (true, "change")] {
                let vars = minijinja::context!(phase, address => "127.0.0.1:1234",
                    dir => dir.path(), output_file => dir.path().join("output"),
                    http_url => "http://localhost", https_url => "https://localhost", brokers => "localhost:1234");
                fixture.prepare.install(&dir.path().join(phase), &vars)?;
                let config = rendered(fixture.template(change), &vars)?;
                match &fixture.probe {
                    Probe::PipelineNode(node) => {
                        let original =
                            json!({"nodes":{"input":{},"out":{"config":{"path":"base"}}}});
                        let subject = json!({"type":urn,"config":config});
                        let candidate = node.configure(change, &original, subject, &vars)?;
                        assert!(candidate["nodes"]["subject"].is_object(), "{urn}");
                    }
                    Probe::OtlpHttpHeader(header) => {
                        let _ = header.consumer("http://localhost", change)?;
                    }
                    _ => (),
                }
            }
        }
        Ok(())
    }

    /// Scenario: a processor changes a typed setting and a marked string in its second configuration.
    /// Guarantees: rendering preserves JSON types, selects the right phase, and rejects undefined variables.
    #[test]
    fn renders_typed_phase_configs() {
        let fixture: Fixture = serde_json::from_value(json!({
            "urn":"urn:otel:processor:test", "probe":{"kind":"pipeline-node","role":"processor"},
            "config":{"enabled":false,"count":1,"value":"{{ phase }}"},
            "change_config":{"enabled":true,"count":2,"value":"{{ phase }}"}
        }))
        .unwrap();
        for (change, phase, count) in [(false, "add", 1), (true, "change", 2)] {
            assert_eq!(
                rendered(fixture.template(change), json!({"phase":phase})).unwrap(),
                json!({"enabled":change,"count":count,"value":phase})
            );
        }
        assert!(rendered(fixture.template(false), json!({})).is_err());
    }
}
