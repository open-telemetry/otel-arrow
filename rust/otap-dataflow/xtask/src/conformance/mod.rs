// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Run local deployment scenarios and independent source checks on the working tree.
mod cli;
mod coverage;
mod evidence;
mod experiment;
mod html;
mod report;
mod runner;

use anyhow::{Context, Result, ensure};
use cli::Check;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use otel_arrow_dfe_conformance_model::{Observations, Operation, OperationOutcome, catalog};
const DFE: &str = "rust/otap-dataflow";
const DOCS: &str = "rust/otap-dataflow/docs/conformance";
fn git(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("--literal-pathspecs")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn read_base(base: &str, path: &str) -> Result<Option<Vec<u8>>> {
    // A failing git show can be a missing object as well as a missing path.
    if git(&["ls-tree", "-z", base, "--", path])?.is_empty() {
        return Ok(None);
    }
    Ok(Some(git(&["show", &format!("{base}:{path}")])?))
}

fn repository_file(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_relative(),
        "expected a repository-relative file: {}",
        path.display()
    );
    let absolute = path
        .canonicalize()
        .with_context(|| format!("missing {}", path.display()))?;
    ensure!(absolute.is_file(), "expected file at {}", path.display());
    Ok(absolute
        .strip_prefix(std::env::current_dir()?.canonicalize()?)?
        .to_owned())
}

fn write_metrics(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, data)?;
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    if args == ["--help"] || args == ["-h"] {
        println!("{}", cli::HELP);
        return Ok(());
    }
    let opt = cli::parse(args)?;
    let root = String::from_utf8(git(&["rev-parse", "--show-toplevel"])?)?;
    let root = Path::new(root.trim());
    std::env::set_current_dir(root.join(DFE))?;
    let sha = String::from_utf8(git(&["rev-parse", "HEAD"])?)?
        .trim()
        .to_owned();
    if let Some(urn) = opt.component.as_deref() {
        let (report, passed) = runner::component(root, &sha, urn, &opt)?;
        report::print_component(&report);
        if let Some(path) = opt.metrics {
            write_metrics(&path, &serde_json::to_vec_pretty(&report)?)?;
        }
        if let Some(path) = opt.html {
            html::export(
                &path,
                opt.open,
                root,
                html::component_context(&report, passed),
            )?;
        }
        ensure!(passed, "component conformance checks incomplete for {urn}");
        return Ok(());
    }
    let base = opt
        .base
        .as_ref()
        .map(|b| -> Result<String> {
            Ok(String::from_utf8(git(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{b}^{{commit}}"),
            ])?)?
            .trim()
            .to_owned())
        })
        .transpose()?;
    // Only deployment checks belong to the driver catalog. In particular, a
    // registry-only run does not require any engine binaries or fixtures.
    let catalog = match &opt.check {
        Some(Check::Semconv) => Default::default(),
        Some(Check::Deployment(id)) => {
            let check = catalog()?
                .remove(id)
                .with_context(|| format!("{id} missing from catalog"))?;
            ensure!(
                check.scenario.is_some(),
                "{id} requires a deployment scenario"
            );
            [(id.clone(), check)].into()
        }
        None => catalog()?,
    };
    let tools = (!opt.write && opt.check != Some(Check::Semconv)).then(runner::native_tools);
    // Coverage paths are repository-relative. Set the working directory once before
    // starting the independent registry scan, which overlaps deployment and coverage.
    std::env::set_current_dir(root)?;
    let now = Instant::now();
    let registry = opt.run_registry().then(|| {
        let workspace = root.join(DFE);
        std::thread::spawn(move || crate::semconv::check_registry(&workspace))
    });
    let mut problems = Vec::new();
    let mut observed = Observations::default();
    if let Some(tools) = tools {
        let result = tools.and_then(|paths| {
            runner::collect(root, &sha, &opt, &mut observed, &mut problems, paths)
        });
        if let Err(error) = result {
            problems.push(format!("{error:#}"));
        }
        for (id, _) in catalog
            .iter()
            .filter(|(_, c)| c.selected(None) && c.scenario.is_some())
        {
            if observed.checks.get(id) != Some(&true) {
                problems.push(match observed.check_errors.get(id) {
                    Some(detail) => format!("{id}: {detail}"),
                    None => format!("No passing candidate observation for {id}"),
                });
            }
        }
        for (urn, rollout) in &observed.rollouts {
            for op in Operation::names() {
                let passed = rollout.operations.get(op) == Some(&OperationOutcome::Passed);
                let _ = observed
                    .checks
                    .insert(format!("rollout:{urn}/{op}"), passed);
            }
            if let Some(error) = &rollout.error {
                problems.push(format!("{urn}: {error}"));
            }
        }
    }
    let coverage = if opt.check.is_some() {
        None
    } else {
        super::component_inventory::conformance_inventory(&root.join(DFE))
            .and_then(|(entries, drift)| {
                if let Err(e) = drift {
                    problems.push(format!("source inventory: {e}"));
                }
                coverage::registered(entries)
            })
            .and_then(|current| {
                coverage::check(
                    current,
                    base.as_deref(),
                    opt.write,
                    &observed,
                    &mut problems,
                )
            })
            .map_err(|e| problems.push(format!("Coverage: {e:#}")))
            .ok()
    };
    if opt.write {
        ensure!(problems.is_empty(), "{}", problems.join("\n"));
        println!("Generated {DOCS}/live-support.md");
        return Ok(());
    }
    // Always finish both checks and write their diagnostics, even when one fails.
    let registry = registry.map(|worker| {
        worker
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("registry check panicked")))
            .map_err(|error| format!("{error:#}"))
    });
    if let Some(Err(error)) = &registry {
        problems.push(format!("semconv: {error}"));
    }
    let report = report::Report {
        commit: &sha,
        registry,
        observed,
        coverage,
        blocking_findings: problems,
        elapsed_seconds: now.elapsed().as_secs_f64(),
    };
    report.output(
        root,
        &catalog,
        base.as_deref(),
        opt.metrics.as_deref(),
        opt.html.as_deref(),
        opt.open,
    )?;
    Ok(())
}
