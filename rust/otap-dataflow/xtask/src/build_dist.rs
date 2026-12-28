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
const CONTRIB_EXTENSIONS: &str = "otel-arrow-dfe-contrib-extensions";
/// Engine crates with no `default` feature: listed bare they compile no components.
const NO_DEFAULT_FEATURES: [(&str, &str); 2] = [
    ("otel-arrow-dfe-contrib-nodes", "contrib-nodes"),
    (CONTRIB_EXTENSIONS, "contrib-extensions"),
];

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
        // Run in the output dir, not via `--manifest-path`: Cargo then reads any
        // `.cargo/config.toml` there, and an output path starting with `-` is not a flag.
        let status = Command::new("cargo")
            .args(["build", "--release"])
            .current_dir(&out)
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
        .push(crypto.clone());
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
    // Cargo treats `-` and `_` in package names as the same crate, so two
    // spellings would give two dependency entries for one library.
    let mut spellings: BTreeMap<String, String> = deps
        .keys()
        .map(|name| (name.clone(), name.clone()))
        .collect();
    for c in components {
        validate_name("component crate", &c.name)?;
        let canonical = c.name.replace('_', "-");
        let is_engine = canonical.starts_with(ENGINE_PREFIX);
        if is_engine && c.name != canonical {
            bail!(
                "component {:?}: engine crates are spelled with hyphens, use {canonical:?}",
                c.name
            );
        }
        let spelling = spellings.entry(canonical).or_insert_with(|| c.name.clone());
        if *spelling != c.name {
            bail!(
                "component {:?} is also listed as {spelling:?}: use one spelling",
                c.name
            );
        }
        if is_engine && let Some(f) = c.features.iter().find(|f| f.starts_with("crypto-")) {
            bail!(
                "component {:?}: feature {f:?} would select a second crypto backend, \
                 set dist.crypto instead",
                c.name
            );
        }
        if c.features.is_empty()
            && let Some((_, all)) = NO_DEFAULT_FEATURES.iter().find(|(name, _)| *name == c.name)
        {
            bail!(
                "component {:?} has no default features, so listing it bare compiles no \
                 components: list features (for example {all:?} for all of them)",
                c.name
            );
        }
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
            (None, None, None) if is_engine => engine_source(&c.name),
            // One engine crate from another source would bring a second copy of
            // the shared engine types, and the generated binary would not compile.
            _ if is_engine => bail!(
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

    if spellings.contains_key(&m.dist.name.replace('_', "-")) {
        bail!(
            "dist.name {:?} is also the name of a dependency",
            m.dist.name
        );
    }
    // As the root Cargo.toml does: the auth extensions sign with the same backend.
    if let Some(dep) = deps.get_mut(CONTRIB_EXTENSIONS) {
        dep.features.push(crypto);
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

    if let Some(root) = &engine_path {
        cargo.push_str(&engine_patches(root)?);
    }

    Ok((cargo, MAIN_TEMPLATE.replace("{{LINKED_CRATES}}", &uses)))
}

/// Re-emits the engine checkout's `[patch.crates-io]` path entries with absolute paths.
///
/// The generated project is its own workspace, so Cargo ignores the checkout's
/// patches; without them a dependency on a published engine crate brings a
/// second copy next to the local one.
fn engine_patches(root: &Path) -> anyhow::Result<String> {
    let manifest = root.join("Cargo.toml");
    // A missing checkout is reported by the build, with the path of the crate it wanted.
    let Ok(text) = std::fs::read_to_string(&manifest) else {
        return Ok(String::new());
    };
    let doc: toml::Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", manifest.display()))?;
    let patches = doc
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(toml::Value::as_table);
    let mut out = String::new();
    for (name, spec) in patches.into_iter().flatten() {
        if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
            let path = abs(root, Path::new(path));
            out.push_str(&format!(
                "{name} = {{ path = {} }}\n",
                toml_str(&path.to_string_lossy())
            ));
        }
    }
    if !out.is_empty() {
        out.insert_str(0, "\n[patch.crates-io]\n");
    }
    Ok(out)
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
use otel_arrow_dfe_controller::{BuildInfo, Controller, ControllerRunOptions};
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
        build_info: BuildInfo {
            service_name: Some(env!("CARGO_BIN_NAME").to_string()),
            service_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        },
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

    /// Scenario: manifest paths are resolved against an absolute and a relative base.
    /// Guarantees: the result is absolute, sits under the base, and is not a
    /// Windows verbatim (`\\?\`) path, which Cargo.toml path entries cannot use.
    #[test]
    fn abs_yields_plain_absolute_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let got = abs(dir.path(), Path::new("sub/crate"));
        assert!(got.is_absolute());
        assert_eq!(got, dir.path().join("sub/crate"));

        let from_relative = abs(Path::new("rel"), Path::new("x"));
        assert!(from_relative.is_absolute());
        assert!(from_relative.ends_with("rel/x"));
        for p in [got, from_relative] {
            assert!(!p.to_string_lossy().starts_with(r"\\?\"), "{p:?}");
        }
    }

    /// Expected absolute form of a manifest path, per platform. `abs` itself is
    /// covered by `abs_yields_plain_absolute_paths`.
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

    /// Scenario: the generated `main.rs`, with and without linked crates.
    /// Guarantees: it parses as Rust, so a syntax slip in `MAIN_TEMPLATE` (a raw
    /// string the compiler never sees) fails here. Engine API drift is not covered.
    #[test]
    fn generated_main_is_valid_rust() {
        for yaml in [
            "dist: {name: c, output_path: o}\n",
            "dist: {name: c, output_path: o}\n\
             receivers: [{crate: otel-arrow-dfe-core-nodes}, {crate: my_node, version: \"1\"}]\n",
        ] {
            let (_, main) = generate(&parse(yaml), Path::new(".")).expect("generates");
            let file = syn::parse_file(&main).expect("main.rs parses");
            assert!(
                file.items
                    .iter()
                    .any(|item| matches!(item, syn::Item::Fn(f) if f.sig.ident == "main"))
            );
        }
    }

    /// Scenario: contrib-extensions is listed, with `dist.crypto: openssl`.
    /// Guarantees: it gets the same crypto feature as otap, as in the root
    /// Cargo.toml, so the auth extensions do not fail to sign at runtime.
    #[test]
    fn forwards_crypto_to_contrib_extensions() {
        let deps = deps_of(
            "dist: {name: c, output_path: o, crypto: openssl}\n\
             extensions: [{crate: otel-arrow-dfe-contrib-extensions, features: [oauth2-client-auth]}]\n",
        );
        let features = |name: &str| -> Vec<String> {
            deps[name]["features"]
                .as_array()
                .expect("features")
                .iter()
                .map(|f| f.as_str().expect("string").to_string())
                .collect()
        };
        assert_eq!(
            features("otel-arrow-dfe-contrib-extensions"),
            ["oauth2-client-auth", "crypto-openssl"]
        );
        assert_eq!(features("otel-arrow-dfe-otap"), ["crypto-openssl"]);
    }

    /// Scenario: `dist.engine_path` points at a checkout whose Cargo.toml has a
    /// `[patch.crates-io]` path entry and a non-path entry.
    /// Guarantees: the path entry is re-emitted with an absolute path, the other
    /// is left out, and no patch table is emitted without `engine_path`.
    #[test]
    fn engine_path_carries_over_checkout_patches() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[patch.crates-io]\n\
             otel-arrow-dfe-pdata-views = { path = \"crates/pdata-views\" }\n\
             other = { git = \"https://example.com/o.git\" }\n",
        )
        .expect("write Cargo.toml");
        let yaml = format!(
            "dist: {{name: c, output_path: o, engine_path: {}}}\n",
            toml_str(&dir.path().to_string_lossy())
        );
        let (cargo, _) = generate(&parse(&yaml), Path::new(".")).expect("generates");
        let doc: toml::Table = toml::from_str(&cargo).expect("Cargo.toml parses");
        let patches = doc["patch"]["crates-io"].as_table().expect("patch table");
        assert_eq!(patches.len(), 1);
        // Compared as paths: Windows rewrites the separators.
        assert_eq!(
            patches["otel-arrow-dfe-pdata-views"]["path"]
                .as_str()
                .map(Path::new),
            Some(&*dir.path().join("crates/pdata-views"))
        );

        let (plain, _) =
            generate(&parse("dist: {name: c, output_path: o}\n"), Path::new(".")).expect("ok");
        assert!(!plain.contains("[patch"));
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
            // one crate under two spellings, or an engine crate with underscores
            "dist: {name: c, output_path: o}\n\
             receivers: [{crate: my-node, version: \"1\"}, {crate: my_node, version: \"1\"}]\n",
            "dist: {name: c, output_path: o}\nreceivers: [{crate: otel_arrow_dfe_core_nodes}]\n",
            // dist named like one of its dependencies
            "dist: {name: my_node, output_path: o}\nreceivers: [{crate: my-node, version: \"1\"}]\n",
            "dist: {name: otel-arrow-dfe-otap, output_path: o}\n",
            // a second crypto backend through component features
            "dist: {name: c, output_path: o, crypto: openssl}\n\
             receivers: [{crate: otel-arrow-dfe-core-nodes, features: [otlp, crypto-ring]}]\n",
            // contrib crates have no default feature: bare selects nothing
            "dist: {name: c, output_path: o}\nreceivers: [{crate: otel-arrow-dfe-contrib-nodes}]\n",
            "dist: {name: c, output_path: o}\n\
             extensions: [{crate: otel-arrow-dfe-contrib-extensions}]\n",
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
