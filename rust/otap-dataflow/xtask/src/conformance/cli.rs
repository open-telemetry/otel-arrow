// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Command-line options and scope validation.
use super::html;
use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeSet, path::PathBuf};

pub(super) const HELP: &str = r"cargo xtask conformance [--check ID | --component FULL_URN | --base REF] [--metrics PATH] [--html PATH] [--open]
  Run the registry preflight and native pipeline suite on the current working tree.
  --check embedded-ui observes the dashboard's YAML signal catalog against a deployed engine.
  --check retry-recovery verifies that a deployed retry processor recovers a refused OTLP log.
  --check wire-fidelity compares structured log records across the OTAP wire.
  --check backpressure-fanout stalls one destination and verifies delivery to both.
  --check backpressure-content-router checks admission on a blocked content route.
  --check backpressure-type-router blocks the logs route while the metrics route stays idle.
  --check finite-id-drain checks admitted log IDs across graceful shutdown.
  --check semconv compares the registry with production Rust declarations without building or running the engine.
  --component FULL_URN checks one factory, its released configurations, deployed scenarios and coverage gaps.
  --base REF compares live rollout coverage, including uncommitted changes, with a local Git revision.
             Use a branch (e.g. origin/main), tag, or commit SHA.
  --with NAME also runs fixtures requiring this prerequisite (repeatable).
  YAML checks separate required conditions (establish), assertions (expect) and diagnostics (observe).
  Failed or inconclusive checks exit unsuccessfully. Diagnostic values never gate a run.
  --metrics PATH writes the results and blocking findings as JSON.
  --html PATH exports a self-contained HTML report, including findings on an unsuccessful run.
  --open opens the HTML report in the default browser (default path: target/conformance.html).
  --write-support regenerates the inventory table only.";

#[derive(PartialEq, Eq)]
pub(super) enum Check {
    Deployment(String),
    Semconv,
}

#[derive(Default)]
pub(super) struct Options {
    pub(super) component: Option<String>,
    pub(super) base: Option<String>,
    pub(super) metrics: Option<PathBuf>,
    pub(super) html: Option<PathBuf>,
    pub(super) open: bool,
    pub(super) check: Option<Check>,
    pub(super) prerequisites: BTreeSet<String>,
    pub(super) write: bool,
}

impl Options {
    pub(super) fn run_registry(&self) -> bool {
        !self.write && matches!(self.check, None | Some(Check::Semconv))
    }
}

pub(super) fn parse(args: &[String]) -> Result<Options> {
    let mut opt = Options::default();
    let mut args = args.iter();
    let cwd = std::env::current_dir()?;
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .with_context(|| format!("missing value for {flag}"))
        };
        match flag.as_str() {
            "--open" => opt.open = true,
            "--write-support" => opt.write = true,
            "--check" => {
                ensure!(opt.check.is_none(), "select one --check");
                opt.check = Some(match value()?.as_str() {
                    "semconv" => Check::Semconv,
                    id if otel_arrow_dfe_conformance_model::catalog()?
                        .get(id)
                        .and_then(|check| check.scenario)
                        .is_some_and(|s| s.standalone()) =>
                    {
                        Check::Deployment(id.to_owned())
                    }
                    id => bail!("unknown --check {id}. See cargo xtask conformance --help"),
                });
            }
            "--component" => ensure!(
                opt.component.replace(value()?.clone()).is_none(),
                "select one component"
            ),
            "--base" => opt.base = Some(value()?.clone()),
            "--html" | "--metrics" => {
                let value = value()?;
                ensure!(
                    !value.is_empty() && !value.starts_with("--"),
                    "{flag} requires an output path"
                );
                let target = if flag == "--html" {
                    &mut opt.html
                } else {
                    &mut opt.metrics
                };
                *target = Some(cwd.join(value));
            }
            "--with" => {
                let _ = opt.prerequisites.insert(value()?.clone());
            }
            _ => bail!("unknown conformance option {flag}"),
        }
    }
    if opt.open && opt.html.is_none() {
        opt.html = Some(cwd.join("target/conformance.html"));
    }
    if let (Some(html), Some(metrics)) = (&opt.html, &opt.metrics) {
        ensure!(
            html::destination(html)? != html::destination(metrics)?,
            "--html and --metrics require different output paths"
        );
    }
    ensure!(
        !opt.write
            || (opt.base.is_none()
                && opt.metrics.is_none()
                && opt.html.is_none()
                && opt.prerequisites.is_empty()),
        "--write-support is a standalone operation"
    );
    ensure!(
        opt.component.is_none() || (opt.base.is_none() && !opt.write),
        "--component runs a local component check; --base and --write-support require the full inventory"
    );
    ensure!(
        opt.check.is_none()
            || (opt.component.is_none()
                && opt.base.is_none()
                && opt.prerequisites.is_empty()
                && !opt.write),
        "--check selects a single check and cannot be combined with --component, --base, --with or --write-support"
    );
    Ok(opt)
}

#[cfg(test)]
mod tests {
    use super::parse;
    use otel_arrow_dfe_conformance_model::Observations;
    use serde_json::json;

    /// Scenario: An export flag is followed by another flag instead of a path.
    /// Guarantees: Neither output consumes --open as a filename.
    #[test]
    fn output_requires_a_path() {
        for flag in ["--metrics", "--html"] {
            assert!(parse(&[flag.into(), "--open".into()]).is_err());
        }
    }

    /// Scenario: An author selects the UI deployment or an unknown preflight.
    /// Guarantees: A standalone UI run cannot start the registry check.
    #[test]
    fn standalone_check_selects_one_source() {
        let options = parse(&["--check".into(), "embedded-ui".into()]).unwrap();
        assert!(!options.run_registry());
        assert!(parse(&["--check".into(), "unknown".into()]).is_err());
        assert!(
            parse(&["--check".into(), "semconv".into()])
                .unwrap()
                .run_registry()
        );
    }

    /// Scenario: an author passes a focused component report as full candidate evidence.
    /// Guarantees: The checker rejects the scoped schema and the CLI keeps focused and PR review modes distinct.
    #[test]
    fn focused_evidence_cannot_satisfy_full_review() {
        let report = json!({"component":"urn:otel:processor:transform","commit":"head",
            "factory_validation":true,"operations":{},"finding":null});
        assert!(serde_json::from_value::<Observations>(report).is_err());
        let args = [
            "--component",
            "urn:otel:processor:transform",
            "--base",
            "main",
        ]
        .map(String::from);
        assert!(parse(&args).is_err());
    }

    /// Scenario: an author requests a browser, conflicting output paths, or a table-only run.
    /// Guarantees: opening implies an HTML destination and incompatible outputs fail before running checks.
    #[test]
    fn export_options_select_distinct_destinations() {
        let parse = |args: &[&str]| {
            super::parse(&args.iter().copied().map(str::to_owned).collect::<Vec<_>>())
        };
        let opt = parse(&["--open"]).unwrap();
        assert!(opt.open && opt.html.unwrap().ends_with("target/conformance.html"));
        let opt = parse(&["--open", "--html", "out.html", "--metrics", "out.json"]).unwrap();
        assert!(opt.html.unwrap().ends_with("out.html"));
        for args in [
            &["--open", "--write-support"][..],
            &["--metrics", "same", "--html", "./same"],
            &["--html", "--open"],
        ] {
            assert!(parse(args).is_err());
        }
    }
}
