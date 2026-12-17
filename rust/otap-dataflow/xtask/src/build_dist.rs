// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `cargo xtask build-dist <manifest.yaml> [--skip-compilation]`
//!
//! Generates a custom OTAP dataflow engine distribution from an OCB-style YAML
//! manifest (see issue #5172). The manifest lists component crates under the
//! familiar `receivers` / `processors` / `exporters` / `extensions` sections;
//! the generator emits a standalone Cargo project whose `main.rs` links each
//! crate so its `linkme` factory registrations are visible to the engine.
//!
//! ```yaml
//! dist:
//!   name: my-collector
//!   version: 0.1.0
//!   output_path: ./my-collector
//!   # engine_version: 0.70.0      # defaults to this checkout's version
//!   # engine_path: /path/to/rust/otap-dataflow  # use a local checkout
//!   # crypto: ring                # ring | aws-lc | openssl | symcrypt
//! receivers:
//!   - crate: otel-arrow-dfe-core-nodes
//!     features: [otlp, otap]
//! exporters:
//!   - crate: otel-arrow-dfe-core-nodes
//!     features: [otlp]
//!   - crate: my-vendor-exporter
//!     version: "1.2"
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use serde::Deserialize;

const ENGINE_PREFIX: &str = "otel-arrow-dfe-";
const CORE_NODES: &str = "otel-arrow-dfe-core-nodes";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    dist: Dist,
    #[serde(default)]
    receivers: Vec<Component>,
    #[serde(default)]
    processors: Vec<Component>,
    #[serde(default)]
    exporters: Vec<Component>,
    #[serde(default)]
    extensions: Vec<Component>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dist {
    name: String,
    #[serde(default = "default_dist_version")]
    version: String,
    output_path: PathBuf,
    engine_version: Option<String>,
    engine_path: Option<PathBuf>,
    #[serde(default = "default_crypto")]
    crypto: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    #[serde(rename = "crate")]
    name: String,
    version: Option<String>,
    path: Option<PathBuf>,
    git: Option<String>,
    #[serde(default)]
    features: Vec<String>,
}

fn default_dist_version() -> String {
    "0.1.0".into()
}

fn default_crypto() -> String {
    "ring".into()
}

/// One resolved Cargo dependency.
#[derive(Debug, Default)]
struct Dep {
    source: String,
    features: Vec<String>,
    default_features: bool,
    linked: bool,
}

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let (manifest_path, compile) = match args {
        [m] => (m, true),
        [m, flag] if flag == "--skip-compilation" => (m, false),
        _ => bail!("usage: cargo xtask build-dist <manifest.yaml> [--skip-compilation]"),
    };
    let manifest_path = Path::new(manifest_path);
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: Manifest = serde_yaml::from_str(&text)
        .with_context(|| format!("parsing {}", manifest_path.display()))?;

    // Relative paths in the manifest are relative to the manifest, as in ocb.
    let base = manifest_path.parent().unwrap_or(Path::new("."));
    let out = base.join(&manifest.dist.output_path);
    let (cargo_toml, main_rs) = generate(&manifest, base)?;

    std::fs::create_dir_all(out.join("src"))?;
    std::fs::write(out.join("Cargo.toml"), cargo_toml)?;
    std::fs::write(out.join("src/main.rs"), main_rs)?;
    // The engine crates need the workspace MSRV; pin it so a stale default toolchain fails early.
    std::fs::write(
        out.join("rust-toolchain.toml"),
        format!(
            "[toolchain]\nchannel = \"{}\"\n",
            env!("CARGO_PKG_RUST_VERSION")
        ),
    )?;
    println!("Generated {}", out.display());

    if compile {
        let status = Command::new("cargo")
            .args(["build", "--release", "--manifest-path"])
            .arg(out.join("Cargo.toml"))
            .status()?;
        if !status.success() {
            bail!("cargo build failed for {}", out.display());
        }
    }
    Ok(())
}

fn generate(m: &Manifest, base: &Path) -> anyhow::Result<(String, String)> {
    let crypto = match m.dist.crypto.as_str() {
        c @ ("ring" | "aws-lc" | "openssl" | "symcrypt") => format!("crypto-{c}"),
        other => bail!("dist.crypto must be ring, aws-lc, openssl or symcrypt, got {other:?}"),
    };
    let engine_version = m
        .dist
        .engine_version
        .clone()
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let engine_path = m.dist.engine_path.as_ref().map(|p| abs(base, p));

    let engine_source = |name: &str| -> String {
        match &engine_path {
            // shortcut: assumes crate `otel-arrow-dfe-<x>` lives in `crates/<x>`,
            // true for the node/engine crates; use an explicit `path` otherwise.
            Some(root) => {
                let dir = root.join("crates").join(&name[ENGINE_PREFIX.len()..]);
                format!("path = {}", toml_str(&dir.to_string_lossy()))
            }
            None => format!("version = {}", toml_str(&engine_version)),
        }
    };

    let mut deps: BTreeMap<String, Dep> = BTreeMap::new();

    // Engine crates the generated main.rs uses directly.
    for name in [
        "otel-arrow-dfe-config",
        "otel-arrow-dfe-controller",
        "otel-arrow-dfe-otap",
    ] {
        let _ = deps.insert(
            name.into(),
            Dep {
                source: engine_source(name),
                default_features: true,
                ..Dep::default()
            },
        );
    }
    deps.get_mut("otel-arrow-dfe-otap")
        .expect("inserted above")
        .features
        .push(crypto);
    // main.rs needs core-nodes for `claim_structured_stdout`; with no node
    // features selected it compiles no nodes.
    let _ = deps.insert(
        CORE_NODES.into(),
        Dep {
            source: engine_source(CORE_NODES),
            ..Dep::default()
        },
    );

    let components = m
        .receivers
        .iter()
        .chain(&m.processors)
        .chain(&m.exporters)
        .chain(&m.extensions);
    for c in components {
        let source = match (&c.version, &c.path, &c.git) {
            (None, None, None) if c.name.starts_with(ENGINE_PREFIX) => engine_source(&c.name),
            (Some(v), None, None) => format!("version = {}", toml_str(v)),
            (None, Some(p), None) => {
                format!("path = {}", toml_str(&abs(base, p).to_string_lossy()))
            }
            (None, None, Some(g)) => format!("git = {}", toml_str(g)),
            _ => bail!(
                "component {:?}: set exactly one of version, path or git \
                 (engine crates may omit all three)",
                c.name
            ),
        };
        let dep = deps.entry(c.name.clone()).or_insert_with(|| Dep {
            source: source.clone(),
            // Node crates gate components behind features; listed features
            // select them, so defaults stay off when any are given.
            default_features: c.features.is_empty(),
            ..Dep::default()
        });
        if dep.source != source && !c.name.starts_with(ENGINE_PREFIX) {
            bail!("component {:?} listed with conflicting sources", c.name);
        }
        dep.linked = true;
        for f in &c.features {
            if !dep.features.contains(f) {
                dep.features.push(f.clone());
            }
        }
    }

    let mut cargo = format!(
        "# Generated by `cargo xtask build-dist`. Do not edit by hand.\n\
         [package]\nname = {}\nversion = {}\nedition = \"2024\"\npublish = false\n\n\
         # Standalone: never join an enclosing workspace.\n[workspace]\n\n\
         [[bin]]\nname = {}\npath = \"src/main.rs\"\n\n[dependencies]\n\
         clap = {{ version = \"4.5\", features = [\"derive\"] }}\n",
        toml_str(&m.dist.name),
        toml_str(&m.dist.version),
        toml_str(&m.dist.name),
    );
    let mut uses = String::new();
    for (name, dep) in &deps {
        let mut line = format!("{name} = {{ {}", dep.source);
        if !dep.default_features {
            line.push_str(", default-features = false");
        }
        if !dep.features.is_empty() {
            let fs: Vec<String> = dep.features.iter().map(|f| toml_str(f)).collect();
            line.push_str(&format!(", features = [{}]", fs.join(", ")));
        }
        line.push_str(" }\n");
        cargo.push_str(&line);
        if dep.linked {
            // shortcut: assumes the lib name is the package name with `-` -> `_`.
            uses.push_str(&format!("use {} as _;\n", name.replace('-', "_")));
        }
    }

    Ok((cargo, MAIN_TEMPLATE.replace("{{LINKED_CRATES}}", &uses)))
}

fn abs(base: &Path, p: &Path) -> PathBuf {
    let joined = base.join(p);
    joined.canonicalize().unwrap_or(joined)
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Mirrors `examples/custom_collector.rs`; keep the two in step.
const MAIN_TEMPLATE: &str = r#"// Generated by `cargo xtask build-dist`. Do not edit by hand.

use std::path::PathBuf;

use clap::Parser;
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_controller::Controller;
use otel_arrow_dfe_controller::startup;
use otel_arrow_dfe_core_nodes::exporters::console_exporter::claim_structured_stdout;
use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;

// Side-effect imports: link each component crate so its `linkme`
// registrations are visible in `OTAP_PIPELINE_FACTORY`.
{{LINKED_CRATES}}
#[derive(Parser, Debug)]
#[command(version, about = "Custom OTAP dataflow distribution")]
struct Args {
    /// Path to the engine configuration file (.yaml or .json)
    #[arg(short = 'c', long, value_name = "FILE")]
    config: PathBuf,

    /// Number of cores to use (0 for all available cores)
    #[arg(long)]
    num_cores: Option<usize>,

    /// Address to bind the HTTP admin server to (e.g. "127.0.0.1:8080")
    #[arg(long)]
    http_admin_bind: Option<String>,

    /// Validate the configuration and exit without starting the engine
    #[arg(long)]
    validate_and_exit: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    otel_arrow_dfe_otap::crypto::install_crypto_provider()
        .map_err(|e| format!("Failed to install rustls crypto provider: {e}"))?;

    let args = Args::parse();
    eprintln!("{}", startup::system_info(&OTAP_PIPELINE_FACTORY, "system"));

    let mut engine_cfg = OtelDataflowSpec::from_file(&args.config)?;
    startup::apply_cli_overrides(&mut engine_cfg, args.num_cores, None, args.http_admin_bind);

    let controller = Controller::new(&OTAP_PIPELINE_FACTORY);
    controller.validate_engine_components(&engine_cfg)?;
    if args.validate_and_exit {
        println!("Configuration '{}' is valid.", args.config.display());
        return Ok(());
    }

    claim_structured_stdout(&engine_cfg);
    let result = controller.run_forever(engine_cfg);
    startup::shutdown_console_and_exit(&result)
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Manifest {
        serde_yaml::from_str(yaml).expect("valid manifest")
    }

    /// Scenario: the same engine crate is listed under receivers and exporters
    /// with different features, next to a third-party crate pinned by version.
    /// Guarantees: one dependency line per crate with the union of features and
    /// defaults off, the crypto feature on otap, and one side-effect `use` per
    /// listed crate (none for engine crates that were not listed).
    #[test]
    fn merges_components_and_links_listed_crates() {
        let m = parse(
            "dist: {name: my-col, output_path: out, engine_version: 0.70.0}\n\
             receivers: [{crate: otel-arrow-dfe-core-nodes, features: [otlp, otap]}]\n\
             exporters:\n\
             - {crate: otel-arrow-dfe-core-nodes, features: [otlp, file]}\n\
             - {crate: my-exporter, version: \"1.2\"}\n",
        );
        let (cargo, main) = generate(&m, Path::new(".")).expect("generates");

        assert!(cargo.contains(
            "otel-arrow-dfe-core-nodes = { version = \"0.70.0\", default-features = false, \
             features = [\"otlp\", \"otap\", \"file\"] }"
        ));
        assert!(cargo.contains("my-exporter = { version = \"1.2\" }"));
        assert!(cargo.contains(
            "otel-arrow-dfe-otap = { version = \"0.70.0\", features = [\"crypto-ring\"] }"
        ));
        assert!(main.contains("use otel_arrow_dfe_core_nodes as _;"));
        assert!(main.contains("use my_exporter as _;"));
        assert!(!main.contains("use otel_arrow_dfe_otap as _;"));
        assert!(!main.contains("{{LINKED_CRATES}}"));
    }

    /// Scenario: a third-party component gives no version, path or git, or an
    /// unknown crypto backend is requested.
    /// Guarantees: generation fails with an error instead of emitting a
    /// Cargo.toml that cannot resolve or silently picks a crypto provider.
    #[test]
    fn rejects_unresolvable_inputs() {
        let no_source = parse("dist: {name: c, output_path: o}\nreceivers: [{crate: foo}]\n");
        assert!(generate(&no_source, Path::new(".")).is_err());

        let bad_crypto = parse("dist: {name: c, output_path: o, crypto: nss}\n");
        assert!(generate(&bad_crypto, Path::new(".")).is_err());
    }
}
