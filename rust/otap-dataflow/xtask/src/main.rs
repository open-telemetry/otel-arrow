// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! See <https://github.com/matklad/cargo-xtask/>.
//!
//! This binary defines various auxiliary build commands, which are not
//! expressible with just `cargo`.
//!
//! This binary is integrated into the `cargo` command line by using an alias in
//! `.cargo/config`.

// This crate is a CLI tool and can use stdout and stderr for logging.
#![allow(clippy::print_stdout)]
#![allow(clippy::print_stderr)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

mod component_inventory;
mod conformance;
mod crates_publish;
mod diagnostics;
mod genproto;
mod publish_policy;
mod semconv;
mod structure_check;
mod update_semconv;

#[cfg(not(tarpaulin_include))]
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let task = args.next();

    match task {
        None => print_help(),
        Some(task) => match task.as_str() {
            "check" => check_all(parse_check_options(&args.collect::<Vec<_>>())?),
            "quick-check" => {
                ensure_no_extra_args("quick-check", &args.collect::<Vec<_>>())?;
                quick_check()
            }
            "check-benches" => {
                ensure_no_extra_args("check-benches", &args.collect::<Vec<_>>())?;
                check_benches()
            }
            "compile-proto" => {
                ensure_no_extra_args("compile-proto", &args.collect::<Vec<_>>())?;
                genproto::compile_proto()?;
                Ok(())
            }
            "semconv-check" => {
                ensure_no_extra_args("semconv-check", &args.collect::<Vec<_>>())?;
                semconv::check()
            }
            "semconv-inventory" => {
                ensure_no_extra_args("semconv-inventory", &args.collect::<Vec<_>>())?;
                semconv::print_inventory()
            }
            "semconv-graph" => {
                let args = args.collect::<Vec<_>>();
                let output = match args.as_slice() {
                    [] => None,
                    [output] => Some(Path::new(output)),
                    _ => {
                        anyhow::bail!("`cargo xtask semconv-graph` accepts at most one output path")
                    }
                };
                semconv::render_diagram(output)
            }
            "structure-check" => {
                ensure_no_extra_args("structure-check", &args.collect::<Vec<_>>())?;
                structure_check::run()
            }
            "conformance" => conformance::run(&args.collect::<Vec<_>>()),
            "component-inventory" => component_inventory::run(&args.collect::<Vec<_>>()),
            "crates-publish" => crates_publish::run(&args.collect::<Vec<_>>()),
            "update-semconv" => update_semconv::run(&args.collect::<Vec<_>>()),
            "help" => {
                ensure_no_extra_args("help", &args.collect::<Vec<_>>())?;
                print_help()
            }
            _ => {
                eprintln!("Unknown task: {task}");
                print_help()
            }
        },
    }
}

/// Prints help message.
#[cfg(not(tarpaulin_include))]
pub fn print_help() -> anyhow::Result<()> {
    println!(
        "
Usage: Execute the command using `cargo xtask <task>`, e.g., `cargo xtask check`.

Tasks:
  - check [--diagnostics]: Run the required full validation suite: structure check, cargo fmt --all, cargo clippy --workspace --all-targets, a no_std build of the crates that support it, and cargo test --workspace. The optional diagnostics flag prints end-of-run timing and hotspot summaries.
  - quick-check: Run a faster iterative subset: structure check, cargo fmt --all, cargo clippy --workspace --lib --bins --tests, and cargo test --workspace --lib --bins --tests --no-run. This is not a replacement for `cargo xtask check`.
  - check-benches: Lint and compile bench targets only.
  - structure-check: Validate the entire structure of the project.
  - semconv-check: Check the v2 semantic-convention registry against production Rust telemetry declarations.
  - semconv-inventory: Print the discovered production Rust telemetry inventory as JSON.
  - semconv-graph [output.svg]: Generate the interactive SVG with Weaver v0.28.0 (requires weaver on PATH).
  - compile-proto: Compile the protobufs files
  - conformance [--check embedded-ui | --check retry-recovery | --check semconv | --component FULL_URN | --base REF]: Check registry drift, deployed pipelines and coverage gaps. See conformance --help.
  - component-inventory [--check <baseline>] [--update-baseline] [--format <table|json|yaml>]: Manage and verify the component inventory baseline.
  - crates-publish <plan|check|preflight VERSION [FORECAST_PATH]|publish VERSION>: Plan, validate, preflight, or publish crates.io packages.
  - update-semconv [--version <vX.Y.Z>]: Refresh the vendored semantic conventions registry in vendor/semconv from upstream (requires git and network access). Defaults to re-syncing the tag recorded in vendor/semconv/VERSION.
"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CheckOptions {
    diagnostics: bool,
}

fn parse_check_options(args: &[String]) -> anyhow::Result<CheckOptions> {
    let mut options = CheckOptions::default();
    for arg in args {
        match arg.as_str() {
            "--diagnostics" => options.diagnostics = true,
            _ => anyhow::bail!("Unknown `cargo xtask check` argument: {arg}"),
        }
    }
    Ok(options)
}

fn ensure_no_extra_args(task: &str, args: &[String]) -> anyhow::Result<()> {
    if args.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "`cargo xtask {task}` does not accept extra arguments: {}",
            args.join(" ")
        );
    }
}

fn check_all(options: CheckOptions) -> anyhow::Result<()> {
    let mut diagnostics = options
        .diagnostics
        .then(diagnostics::DiagnosticsCollector::new);

    run_structure_step(diagnostics.as_mut())?;
    run_component_inventory_step(diagnostics.as_mut())?;
    format_all(diagnostics.as_mut())?;
    clippy_all(options, diagnostics.as_mut())?;
    build_no_std()?;
    test_all(options, diagnostics.as_mut())?;

    if let Some(diagnostics) = diagnostics.as_ref() {
        diagnostics.print_summary();
    }

    Ok(())
}

fn quick_check() -> anyhow::Result<()> {
    structure_check::run()?;
    component_inventory::run(&[
        "--check".to_string(),
        "components-baseline.json".to_string(),
    ])?;
    format_all(None)?;
    clippy_quick()?;
    test_quick()?;
    Ok(())
}

fn check_benches() -> anyhow::Result<()> {
    clippy_benches()?;
    compile_benches()?;
    Ok(())
}

fn run_structure_step(
    mut diagnostics: Option<&mut diagnostics::DiagnosticsCollector>,
) -> anyhow::Result<()> {
    let start = Instant::now();
    let result = structure_check::run();
    let duration = start.elapsed();

    if let Some(diagnostics) = &mut diagnostics {
        diagnostics.record_step("structure", duration, step_status_from_result(&result));
    }

    if result.is_err()
        && let Some(diagnostics) = &mut diagnostics
    {
        diagnostics.print_summary();
    }

    result
}

fn run_component_inventory_step(
    mut diagnostics: Option<&mut diagnostics::DiagnosticsCollector>,
) -> anyhow::Result<()> {
    let start = Instant::now();
    let result = component_inventory::run(&[
        "--check".to_string(),
        "components-baseline.json".to_string(),
    ]);
    let duration = start.elapsed();

    if let Some(diagnostics) = &mut diagnostics {
        diagnostics.record_step(
            "component-inventory",
            duration,
            step_status_from_result(&result),
        );
    }

    if result.is_err()
        && let Some(diagnostics) = &mut diagnostics
    {
        diagnostics.print_summary();
    }

    result
}

fn format_all(
    mut diagnostics: Option<&mut diagnostics::DiagnosticsCollector>,
) -> anyhow::Result<()> {
    println!("\u{1F680} Formatting workspace with cargo fmt...");
    let start = Instant::now();
    let result = run("cargo", &["fmt", "--all"]);
    let duration = start.elapsed();

    if let Some(diagnostics) = &mut diagnostics {
        diagnostics.record_step("fmt", duration, step_status_from_result(&result));
    }

    if result.is_err()
        && let Some(diagnostics) = &mut diagnostics
    {
        diagnostics.print_summary();
    }

    result?;
    println!("\u{2705} Formatting completed successfully.\n");
    Ok(())
}

fn clippy_all(
    options: CheckOptions,
    diagnostics: Option<&mut diagnostics::DiagnosticsCollector>,
) -> anyhow::Result<()> {
    println!("\u{1F680} Linting workspace with cargo clippy...");
    let mut args = vec![
        "clippy".to_owned(),
        "--workspace".to_owned(),
        "--all-features".to_owned(),
        "--all-targets".to_owned(),
        "--".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
    ];
    if options.diagnostics {
        args.push("--timings".to_owned());
    }
    args.extend(["--", "-D", "warnings"].into_iter().map(ToOwned::to_owned));

    let start = Instant::now();
    let result = if options.diagnostics {
        let outcome = run_capture("cargo", &args)?;
        let status = outcome.status;
        if let Some(diagnostics) = diagnostics {
            diagnostics.record_compile_step("clippy", &outcome.lines);
            diagnostics.record_step("clippy", start.elapsed(), step_status_from_status(status));
            if !status.success() {
                diagnostics.print_summary();
            }
        }
        ensure_success("cargo", status)
    } else {
        let result = run(
            "cargo",
            &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        );
        if let Some(diagnostics) = diagnostics {
            diagnostics.record_step("clippy", start.elapsed(), step_status_from_result(&result));
            if result.is_err() {
                diagnostics.print_summary();
            }
        }
        result
    };

    result?;
    println!("\u{2705} Clippy linting passed without warnings.\n");
    Ok(())
}

fn clippy_quick() -> anyhow::Result<()> {
    println!("\u{1F680} Linting workspace targets for fast developer checks...");
    run(
        "cargo",
        &[
            "clippy",
            "--workspace",
            "--lib",
            "--bins",
            "--tests",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    println!("\u{2705} Fast clippy linting passed without warnings.\n");
    Ok(())
}

fn build_no_std() -> anyhow::Result<()> {
    // A `no_std` crate builds against `std` in every other configuration, so
    // nothing else in the suite notices a stray `use std::` until a downstream
    // embedded build fails. Each crate here declares `#![no_std]` when its
    // `std` feature is off.
    const NO_STD_PACKAGES: &[&str] = &["otel-arrow-dfe-expohisto"];

    println!("\u{1F680} Building no_std crates without default features...");
    for package in NO_STD_PACKAGES {
        run("cargo", &["build", "-p", package, "--no-default-features"])?;
    }
    println!("\u{2705} no_std builds succeeded.\n");
    Ok(())
}

fn clippy_benches() -> anyhow::Result<()> {
    println!("\u{1F680} Linting workspace bench targets with cargo clippy...");
    run(
        "cargo",
        &["clippy", "--workspace", "--benches", "--", "-D", "warnings"],
    )?;
    println!("\u{2705} Bench clippy linting passed without warnings.\n");
    Ok(())
}

fn test_all(
    options: CheckOptions,
    diagnostics: Option<&mut diagnostics::DiagnosticsCollector>,
) -> anyhow::Result<()> {
    println!("\u{1F680} Running workspace tests with cargo test...");
    let mut args = vec!["test".to_owned(), "--workspace".to_owned()];
    if options.diagnostics {
        args.push("--timings".to_owned());
    }

    let start = Instant::now();
    let result = if options.diagnostics {
        let outcome = run_capture("cargo", &args)?;
        let status = outcome.status;
        if let Some(diagnostics) = diagnostics {
            diagnostics.record_compile_step("test", &outcome.lines);
            diagnostics.record_test_binaries(&outcome.lines);
            diagnostics.record_step("test", start.elapsed(), step_status_from_status(status));
            if !status.success() {
                diagnostics.print_summary();
            }
        }
        ensure_success("cargo", status)
    } else {
        let result = run("cargo", &["test", "--workspace"]);
        if let Some(diagnostics) = diagnostics {
            diagnostics.record_step("test", start.elapsed(), step_status_from_result(&result));
            if result.is_err() {
                diagnostics.print_summary();
            }
        }
        result
    };

    result?;
    println!("\u{2705} All tests passed successfully.\n");
    Ok(())
}

fn test_quick() -> anyhow::Result<()> {
    println!("\u{1F680} Compiling fast workspace test targets (no benches/examples/doctests)...");
    run(
        "cargo",
        &[
            "test",
            "--workspace",
            "--lib",
            "--bins",
            "--tests",
            "--no-run",
        ],
    )?;
    println!("\u{2705} Fast workspace test targets compiled successfully.\n");
    Ok(())
}

fn compile_benches() -> anyhow::Result<()> {
    println!("\u{1F680} Compiling workspace bench targets with cargo check...");
    run("cargo", &["check", "--workspace", "--benches"])?;
    println!("\u{2705} Bench targets compiled successfully.\n");
    Ok(())
}

fn run(command: &str, args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new(command).args(args).status()?;

    ensure_success(command, status)
}

struct CommandOutcome {
    status: ExitStatus,
    lines: Vec<diagnostics::CapturedLine>,
}

fn run_capture(command: &str, args: &[String]) -> anyhow::Result<CommandOutcome> {
    let mut child = Command::new(command)
        .args(args)
        .env("CARGO_TERM_COLOR", "always")
        .env("CARGO_TERM_HYPERLINKS", "false")
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to capture stdout from `{command}`"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to capture stderr from `{command}`"))?;

    let (tx, rx) = mpsc::channel::<diagnostics::CapturedLine>();
    let stdout_tx = tx.clone();
    let stdout_handle = thread::spawn(move || stream_lines(stdout, false, stdout_tx));
    let stderr_handle = thread::spawn(move || stream_lines(stderr, true, tx));

    let mut lines = Vec::new();
    for line in rx {
        if line.is_stderr {
            eprintln!("{}", line.text);
        } else {
            println!("{}", line.text);
        }
        lines.push(line);
    }

    stdout_handle
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader thread panicked"))??;
    stderr_handle
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader thread panicked"))??;

    let status = child.wait()?;
    Ok(CommandOutcome { status, lines })
}

fn stream_lines<R: std::io::Read>(
    reader: R,
    is_stderr: bool,
    tx: mpsc::Sender<diagnostics::CapturedLine>,
) -> anyhow::Result<()> {
    for line in BufReader::new(reader).lines() {
        tx.send(diagnostics::CapturedLine {
            is_stderr,
            text: line?,
        })?;
    }
    Ok(())
}

fn ensure_success(command: &str, status: ExitStatus) -> anyhow::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "Command `{}` failed with status {}",
            command,
            status
        ))
    }
}

fn step_status_from_result(result: &anyhow::Result<()>) -> diagnostics::StepStatus {
    if result.is_ok() {
        diagnostics::StepStatus::Succeeded
    } else {
        diagnostics::StepStatus::Failed
    }
}

fn step_status_from_status(status: ExitStatus) -> diagnostics::StepStatus {
    if status.success() {
        diagnostics::StepStatus::Succeeded
    } else {
        diagnostics::StepStatus::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_check_options_accepts_diagnostics_flag() {
        let args = vec!["--diagnostics".to_owned()];
        let options = parse_check_options(&args).expect("flag should parse");
        assert!(options.diagnostics);
    }

    #[test]
    fn parse_check_options_rejects_unknown_flag() {
        let args = vec!["--unknown".to_owned()];
        assert!(parse_check_options(&args).is_err());
    }

    #[test]
    fn non_check_tasks_reject_extra_args() {
        let args = vec!["--diagnostics".to_owned()];
        assert!(ensure_no_extra_args("quick-check", &args).is_err());
    }
}
