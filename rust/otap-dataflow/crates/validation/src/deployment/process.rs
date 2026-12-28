// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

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
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if let Some(status) = self.child.try_wait()? {
                        anyhow::ensure!(status.success(), "engine shutdown: {status}");
                        return Ok(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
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
