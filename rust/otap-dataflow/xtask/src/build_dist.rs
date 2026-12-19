// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `cargo xtask build-dist <manifest.yaml> [--skip-compilation]`
//!
//! Generates a custom OTAP dataflow engine distribution from a YAML build
//! manifest (see issue #5172). The manifest lists component crates under the
//! familiar `receivers` / `processors` / `exporters` / `extensions` sections;
//! the generator emits a standalone Cargo project whose `main.rs` links each
//! crate so its `linkme` factory registrations are visible to the engine.
//!
//! `dist.engine` and `config_styles` follow the shared-builder sketch in the
//! OTel-Arrow Phase 3 proposal (#3258) so manifests stay forward compatible;
//! this generator builds only the Rust engine with its native configuration.
//!
//! ```yaml
//! dist:
//!   name: my-collector
//!   version: 0.1.0
//!   output_path: ./my-collector
//!   # engine_version: 0.70.0      # defaults to this checkout's version
//!   # engine_path: /path/to/rust/otap-dataflow  # use a local checkout
//!   # crypto: ring                # ring | aws-lc | openssl | symcrypt
//!   # engine: rust                # rust | auto (go and mixed are not supported)
//! # config_styles: [dfe]          # only the engine's native style is supported
//! receivers:
//!   - crate: otel-arrow-dfe-core-nodes
//!     features: [otlp, otap]
//! exporters:
//!   - crate: otel-arrow-dfe-core-nodes
//!     features: [otlp]
//!   - crate: my-vendor-exporter
//!     version: "1.2"            # or path:, or git: with optional rev/tag/branch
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
    config_styles: Option<Vec<String>>,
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
    engine: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    #[serde(rename = "crate")]
    name: String,
    version: Option<String>,
    path: Option<PathBuf>,
    git: Option<String>,
    /// Pins a `git` source; at most one of `rev`, `tag` or `branch`.
    rev: Option<String>,
    tag: Option<String>,
    branch: Option<String>,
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

    // Relative paths in the manifest are relative to the manifest file.
    let base = manifest_path.parent().unwrap_or(Path::new("."));
    let out = base.join(&manifest.dist.output_path);
    let (cargo_toml, main_rs) = generate(&manifest, base)?;

    std::fs::create_dir_all(out.join("src"))?;
    std::fs::write(out.join("Cargo.toml"), cargo_toml)?;
    std::fs::write(out.join("src/main.rs"), main_rs)?;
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
    match m.dist.engine.as_deref() {
        // `auto` resolves to rust: only Rust crates can be listed here.
        None | Some("rust" | "auto") => {}
        Some(other) => bail!(
            "dist.engine {other:?} is not supported: this generator builds only the Rust engine \
             (use rust or auto)"
        ),
    }
    if let Some(styles) = &m.config_styles
        && (styles.is_empty() || styles.iter().any(|s| s != "dfe"))
    {
        bail!("config_styles {styles:?} is not supported: only [dfe], the native configuration");
    }
    if m.dist.engine_version.is_some() && m.dist.engine_path.is_some() {
        bail!("dist: set at most one of engine_version or engine_path");
    }
    validate_name("dist.name", &m.dist.name)?;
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
        validate_name("component crate", &c.name)?;
        let pin = match (&c.git, &c.rev, &c.tag, &c.branch) {
            (_, None, None, None) => String::new(),
            (Some(_), Some(v), None, None) => format!(", rev = {}", toml_str(v)),
            (Some(_), None, Some(v), None) => format!(", tag = {}", toml_str(v)),
            (Some(_), None, None, Some(v)) => format!(", branch = {}", toml_str(v)),
            _ => bail!(
                "component {:?}: rev, tag and branch need git and are mutually exclusive",
                c.name
            ),
        };
        let source = match (&c.version, &c.path, &c.git) {
            (None, None, None) if c.name.starts_with(ENGINE_PREFIX) => engine_source(&c.name),
            // One engine crate from another source would bring a second copy of
            // the shared engine types, and the generated binary would not compile.
            _ if c.name.starts_with(ENGINE_PREFIX) => bail!(
                "component {:?}: engine crates take their source from \
                 dist.engine_version or dist.engine_path, not version, path or git",
                c.name
            ),
            (Some(v), None, None) => format!("version = {}", toml_str(v)),
            (None, Some(p), None) => {
                format!("path = {}", toml_str(&abs(base, p).to_string_lossy()))
            }
            (None, None, Some(g)) => format!("git = {}{pin}", toml_str(g)),
            _ => bail!(
                "component {:?}: set exactly one of version, path or git \
                 (engine crates may omit all three)",
                c.name
            ),
        };
        let dep = deps.entry(c.name.clone()).or_insert_with(|| Dep {
            source: source.clone(),
            ..Dep::default()
        });
        if dep.source != source {
            bail!("component {:?} listed with conflicting sources", c.name);
        }
        // Node crates gate components behind features; listed features select
        // them, so defaults stay on only if some entry lists the crate bare.
        dep.default_features |= c.features.is_empty();
        dep.linked = true;
        for f in &c.features {
            if !dep.features.contains(f) {
                dep.features.push(f.clone());
            }
        }
    }

    let mut cargo = format!(
        "# Generated by `cargo xtask build-dist`. Do not edit by hand.\n\
         [package]\nname = {}\nversion = {}\nedition = \"2024\"\nrust-version = {}\npublish = false\n\n\
         # Standalone: never join an enclosing workspace.\n[workspace]\n\n\
         [[bin]]\nname = {}\npath = \"src/main.rs\"\n\n[dependencies]\n\
         clap = {{ version = \"4.5\", features = [\"derive\"] }}\n",
        toml_str(&m.dist.name),
        toml_str(&m.dist.version),
        toml_str(env!("CARGO_PKG_RUST_VERSION")),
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
    // Not canonicalize: it needs the path to exist and yields `\\?\` paths on Windows.
    let joined = base.join(p);
    std::path::absolute(&joined).unwrap_or(joined)
}

/// Names are spliced into Cargo.toml keys, `use` paths and `crates/<x>` dirs.
fn validate_name(what: &str, name: &str) -> anyhow::Result<()> {
    let valid = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && name != ENGINE_PREFIX;
    if !valid {
        bail!(
            "{what} {name:?}: must be a Cargo identifier (ASCII letter, then letters, digits, - or _)"
        );
    }
    if name == "clap" {
        bail!("{what} {name:?}: clap is already a dependency of the generated binary");
    }
    Ok(())
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Startup checks and signal handling follow `src/main.rs`; keep them in step.
const MAIN_TEMPLATE: &str = r#"// Generated by `cargo xtask build-dist`. Do not edit by hand.

use std::path::PathBuf;

use clap::Parser;
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_controller::startup;
use otel_arrow_dfe_controller::{Controller, ControllerRunOptions};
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

    let run_options = ControllerRunOptions {
        handle_os_signals: true,
        ..Default::default()
    };
    let controller = Controller::new(&OTAP_PIPELINE_FACTORY);
    controller.validate_engine_components(&engine_cfg)?;
    startup::validate_controller_extensions(&engine_cfg, &run_options.extensions)?;
    _ = OTAP_PIPELINE_FACTORY.compile_initial_context(&engine_cfg.resolve())?;
    if args.validate_and_exit {
        println!("Configuration '{}' is valid.", args.config.display());
        return Ok(());
    }

    claim_structured_stdout(&engine_cfg);
    let result = controller.run_forever_with_options(engine_cfg, run_options);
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

    /// Generates and parses Cargo.toml, returning the `[dependencies]` table.
    fn deps_of(yaml: &str) -> toml::Table {
        let (cargo, _) = generate(&parse(yaml), Path::new("/base")).expect("generates");
        let mut doc: toml::Table = toml::from_str(&cargo).expect("Cargo.toml parses");
        match doc.remove("dependencies") {
            Some(toml::Value::Table(t)) => t,
            other => panic!("no [dependencies]: {other:?}"),
        }
    }

    /// Expected absolute form of a manifest path, per platform.
    fn at(p: &str) -> String {
        abs(Path::new("/base"), Path::new(p))
            .to_string_lossy()
            .into_owned()
    }

    /// Scenario: components use path and pinned git sources, and the dist points
    /// at a local engine checkout.
    /// Guarantees: path sources are absolute, git pins are emitted, and engine
    /// crates resolve to `<engine_path>/crates/<suffix>`.
    #[test]
    fn emits_path_git_and_engine_path_sources() {
        let deps = deps_of(
            "dist: {name: c, output_path: o, engine_path: eng}\n\
             receivers: [{crate: otel-arrow-dfe-core-nodes, features: [otlp]}]\n\
             exporters:\n\
             - {crate: local-exp, path: ../local}\n\
             - {crate: git-exp, git: \"https://example.com/x.git\", tag: v1}\n",
        );
        assert_eq!(deps["local-exp"]["path"].as_str(), Some(&*at("../local")));
        assert_eq!(
            deps["git-exp"]["git"].as_str(),
            Some("https://example.com/x.git")
        );
        assert_eq!(deps["git-exp"]["tag"].as_str(), Some("v1"));
        assert_eq!(
            deps["otel-arrow-dfe-core-nodes"]["path"].as_str(),
            Some(&*at("eng/crates/core-nodes"))
        );
        assert!(deps.contains_key("clap"));
    }

    /// Scenario: an engine crate that is pre-inserted by the generator is listed
    /// with no features.
    /// Guarantees: it keeps the engine source and its default features (so its
    /// nodes are actually compiled).
    #[test]
    fn bare_engine_entry_keeps_defaults() {
        let deps = deps_of(
            "dist: {name: c, output_path: o, engine_version: 0.70.0}\n\
             receivers: [{crate: otel-arrow-dfe-core-nodes}]\n",
        );
        let core = &deps["otel-arrow-dfe-core-nodes"];
        assert_eq!(core.get("default-features"), None);
        assert_eq!(core["version"].as_str(), Some("0.70.0"));
    }

    /// Scenario: a manifest uses the proposed shared-builder fields with values
    /// this generator can honour.
    /// Guarantees: `engine: rust|auto` and `config_styles: [dfe]` are accepted.
    #[test]
    fn accepts_forward_compatible_fields() {
        for yaml in [
            "dist: {name: c, output_path: o, engine: rust}\nconfig_styles: [dfe]\n",
            "dist: {name: c, output_path: o, engine: auto}\n",
        ] {
            assert!(
                generate(&parse(yaml), Path::new(".")).is_ok(),
                "rejected: {yaml}"
            );
        }
    }

    /// Scenario: manifests that are ambiguous or would inject text into the
    /// generated files.
    /// Guarantees: each is rejected instead of silently picking one meaning or
    /// emitting a broken project.
    #[test]
    fn rejects_conflicting_or_unsafe_manifests() {
        for yaml in [
            // both engine sources
            "dist: {name: c, output_path: o, engine_version: 1.0.0, engine_path: e}\n",
            // same crate, different sources (third-party and engine)
            "dist: {name: c, output_path: o}\n\
             receivers: [{crate: x, version: \"1\"}]\nexporters: [{crate: x, path: p}]\n",
            // engine crate from its own source (mixes engine type copies)
            "dist: {name: c, output_path: o}\nexporters: [{crate: otel-arrow-dfe-otap, path: /otap}]\n",
            "dist: {name: c, output_path: o}\nreceivers: [{crate: otel-arrow-dfe-core-nodes, version: \"1\"}]\n",
            // git pins without git, or more than one
            "dist: {name: c, output_path: o}\nreceivers: [{crate: x, version: \"1\", rev: abc}]\n",
            "dist: {name: c, output_path: o}\nreceivers: [{crate: x, git: g, rev: a, tag: b}]\n",
            // unsafe or clashing names
            "dist: {name: \"bad name\", output_path: o}\n",
            "dist: {name: c, output_path: o}\nreceivers: [{crate: ../evil, path: p}]\n",
            "dist: {name: c, output_path: o}\nreceivers: [{crate: clap, version: \"4\"}]\n",
            "dist: {name: c, output_path: o}\nreceivers: [{crate: otel-arrow-dfe-}]\n",
            // engines and config styles this generator cannot build
            "dist: {name: c, output_path: o, engine: go}\n",
            "dist: {name: c, output_path: o, engine: mixed}\n",
            "dist: {name: c, output_path: o}\nconfig_styles: [collector, dfe]\n",
            "dist: {name: c, output_path: o}\nconfig_styles: []\n",
        ] {
            assert!(
                generate(&parse(yaml), Path::new(".")).is_err(),
                "accepted: {yaml}"
            );
        }
    }

    /// Scenario: `run` with `--skip-compilation` on a manifest with a relative
    /// output path.
    /// Guarantees: the project is written next to the manifest, Cargo.toml
    /// parses and carries the MSRV as `rust-version`, and no toolchain file pins
    /// an exact compiler.
    #[test]
    fn run_writes_project_without_compiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest = dir.path().join("builder.yaml");
        std::fs::write(
            &manifest,
            "dist: {name: my-col, output_path: out}\n\
             receivers: [{crate: otel-arrow-dfe-core-nodes, features: [otlp]}]\n",
        )
        .expect("write manifest");

        run(&[
            manifest.to_string_lossy().into_owned(),
            "--skip-compilation".into(),
        ])
        .expect("run succeeds");

        let out = dir.path().join("out");
        let cargo: toml::Table =
            toml::from_str(&std::fs::read_to_string(out.join("Cargo.toml")).expect("Cargo.toml"))
                .expect("parses");
        assert_eq!(
            cargo["package"]["rust-version"].as_str(),
            Some(env!("CARGO_PKG_RUST_VERSION"))
        );
        assert!(out.join("src/main.rs").exists());
        assert!(!out.join("rust-toolchain.toml").exists());
        assert!(run(&["a".into(), "--bogus".into()]).is_err());
    }
}
