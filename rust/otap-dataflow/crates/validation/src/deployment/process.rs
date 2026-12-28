// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Result, ensure};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

// Startup prints the entire component inventory before parsing. Only the
// failure returned by main can identify a migration diagnostic.
fn rejection_matches(stderr: &str, expected: &str) -> bool {
    stderr
        .lines()
        .skip_while(|line| !line.starts_with("Error: "))
        .any(|line| line.contains(expected))
}

/// Native df_engine binary used for validation and live deployments.
pub struct Engine {
    binary: PathBuf,
}

impl Engine {
    /// Resolve the candidate once so every deployment uses the same executable.
    pub fn new(binary: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            binary: binary.as_ref().canonicalize()?,
        })
    }

    fn command(&self, config: &Path) -> Result<Command> {
        let mut cmd = Command::new(&self.binary);
        let _ = cmd.arg("--config").arg(config.canonicalize()?);
        Ok(cmd)
    }

    /// Run configuration preflight and check acceptance or the expected rejection text.
    pub async fn validate(&self, config: &Path, rejection: Option<&str>) -> Result<()> {
        let mut cmd: tokio::process::Command = self.command(config)?.into();
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            cmd.arg("--validate-and-exit").kill_on_drop(true).output(),
        )
        .await??;
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        let valid = match rejection {
            Some(reason) => {
                output.status.code().is_some_and(|code| code > 0)
                    && rejection_matches(&diagnostic, reason)
            }
            None => output.status.success(),
        };
        ensure!(
            valid,
            "{}: {} (expected rejection: {rejection:?}): {diagnostic}",
            config.display(),
            output.status
        );
        Ok(())
    }

    pub(super) fn start(&self, config: &Path, env: &[(&str, String)]) -> Result<Running> {
        let log = config.with_extension("log");
        let file = File::create(&log)?;
        let child = self
            .command(config)?
            .envs(env.iter().map(|(key, value)| (*key, value)))
            .stdout(file.try_clone()?)
            .stderr(file)
            .spawn()?;
        Ok(Running { child, log })
    }
}

pub(super) struct Running {
    child: Child,
    log: PathBuf,
}

impl Running {
    pub(super) async fn finish(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            use nix::{
                sys::signal::{Signal, kill},
                unistd::Pid,
            };
            self.check()?;
            kill(Pid::from_raw(self.child.id().try_into()?), Signal::SIGTERM)?;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(status) = self.child.try_wait()? {
                        anyhow::ensure!(status.success(), "engine shutdown: {status}");
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?
        }
        #[cfg(not(unix))]
        self.check()
    }

    pub(super) fn check(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            anyhow::bail!(
                "engine exited ({status}): {}",
                std::fs::read_to_string(&self.log).unwrap_or_default()
            );
        }
        Ok(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Scenario: A component is named only in the startup banner.
/// Guarantees: An unrelated failure cannot prove a migration.
#[test]
fn ignore_startup_inventory() {
    let stderr = "System Information:\n  Receivers: urn:otel:receiver:otlp\nError: missing-node";
    assert!(!rejection_matches(stderr, "receiver:otlp"));
    assert!(rejection_matches(stderr, "missing-node"));
}
