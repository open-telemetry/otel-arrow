// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Run a candidate engine and observe its pipelines through the production admin client.
mod process;
pub mod syslog;
use anyhow::{Context, Result, bail, ensure};
use otel_arrow_dfe_admin_api::{
    AdminClient, AdminEndpoint, HttpAdminClientSettings,
    engine::ProbeStatus,
    operations::OperationOptions,
    pipelines::{
        PipelineDetails, PipelineRolloutState, ReconfigureOutcome, ReconfigureRequest,
        RolloutStatus,
    },
};
pub use process::Engine;
use std::{path::Path, time::Duration};
use tokio::time::{sleep, timeout};

/// Poll a state observation until it succeeds, errors, or reaches the validation deadline.
pub async fn wait_for(label: &str, mut probe: impl AsyncFnMut() -> Result<bool>) -> Result<()> {
    timeout(Duration::from_secs(12), async {
        loop {
            if probe().await? {
                return Ok(());
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {label}"))?
}

/// Owns one deployed engine process until the session is dropped.
pub struct EngineSession {
    process: process::Running,
    client: AdminClient,
    admin_url: String,
}

impl EngineSession {
    /// Allow the controller to drain and flush exit-time profiles on Unix.
    /// Cancellation or a stuck child still reaches the hard stop in Running::drop.
    pub async fn finish(mut self) -> Result<()> {
        self.process.finish().await
    }

    /// Always finish the deployment, preserving the scenario's error if both
    /// failed. A successful observation still requires a clean engine exit.
    pub async fn finish_with<T>(self, result: Result<T>) -> Result<T> {
        let shutdown = self.finish().await.context("finish live deployment");
        let value = result?;
        shutdown.map(|()| value)
    }

    /// Start the candidate and wait for admin readiness and the requested running core counts.
    pub async fn start(
        engine: &Engine,
        config: &Path,
        env: &[(&str, String)],
        admin_url: String,
        pipelines: &[(&str, &str, usize)],
    ) -> Result<Self> {
        Self::launch(engine, config, env, admin_url, Some(pipelines)).await
    }

    /// Wait for the admin liveness probe only. Use this for negative scenarios
    /// where an intentionally unhealthy pipeline prevents global readiness.
    pub async fn start_live(engine: &Engine, config: &Path, admin_url: String) -> Result<Self> {
        Self::launch(engine, config, &[], admin_url, None).await
    }

    async fn launch(
        engine: &Engine,
        config: &Path,
        env: &[(&str, String)],
        admin_url: String,
        pipelines: Option<&[(&str, &str, usize)]>,
    ) -> Result<Self> {
        let client = AdminClient::builder()
            .http(HttpAdminClientSettings::new(AdminEndpoint::from_url(
                &admin_url,
            )?))
            .build()?;
        let mut process = engine.start(config, env)?;
        let label = if pipelines.is_some() {
            "engine and pipelines to become ready"
        } else {
            "engine liveness"
        };
        let startup = wait_for(label, async || {
            process.check()?;
            let Some(pipelines) = pipelines else {
                return Ok(matches!(client.engine().livez().await, Ok(probe) if probe.status == ProbeStatus::Ok));
            };
            if !matches!(client.engine().readyz().await, Ok(probe) if probe.status == ProbeStatus::Ok) {
                return Ok(false);
            }
            for &(group, id, cores) in pipelines {
                if !matches!(client.pipelines().status(group, id).await, Ok(Some(s)) if s.running_cores == cores) {
                    return Ok(false);
                }
            }
            Ok(true)
        }).await;
        let session = Self {
            process,
            client,
            admin_url,
        };
        if let Err(error) = startup {
            return session.finish_with(Err(error)).await;
        }
        Ok(session)
    }

    /// Use the typed admin endpoints of this candidate.
    #[must_use]
    pub fn client(&self) -> &AdminClient {
        &self.client
    }

    /// Base URL for surfaces without a typed admin endpoint.
    #[must_use]
    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    /// Read the committed pipeline configuration and its active generation.
    pub async fn details(&self, group: &str, id: &str) -> Result<PipelineDetails> {
        self.client
            .pipelines()
            .details(group, id)
            .await?
            .with_context(|| format!("missing pipeline {group}/{id}"))
    }

    /// Probe after submission, then verify convergence. A fast rollout can already
    /// be complete by the time the callback runs. Retain the submission receipt
    /// for diagnostics even when the terminal rollout leaves the live summary.
    pub async fn rollout(
        &self,
        group: &str,
        id: &str,
        request: &ReconfigureRequest,
        after_submission: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<RolloutStatus> {
        let outcome = self
            .client
            .pipelines()
            .reconfigure(group, id, request, &OperationOptions::default())
            .await?;
        let status = match outcome {
            ReconfigureOutcome::Accepted(status) | ReconfigureOutcome::Completed(status) => status,
            other => bail!("{group}/{id} rollout: {other:?}"),
        };
        after_submission()
            .await
            .with_context(|| format!("rollout {}", status.rollout_id))?;
        self.wait_for_rollout(group, id, &status.rollout_id, request)
            .await
            .with_context(|| format!("rollout {}", status.rollout_id))?;
        Ok(status)
    }

    /// Wait for a specific accepted rollout and read back its committed topology.
    pub async fn wait_for_rollout(
        &self,
        group: &str,
        id: &str,
        rollout_id: &str,
        request: &ReconfigureRequest,
    ) -> Result<()> {
        wait_for(rollout_id, async || {
            let current = self
                .client
                .pipelines()
                .rollout_status(group, id, rollout_id)
                .await?
                .context("missing rollout")?;
            match current.state {
                PipelineRolloutState::Succeeded => Ok(true),
                PipelineRolloutState::Failed | PipelineRolloutState::RollbackFailed => {
                    bail!("{group}/{id} rollout failed: {:?}", current.failure_reason)
                }
                _ => Ok(false),
            }
        })
        .await?;
        ensure!(
            self.details(group, id).await?.pipeline == request.pipeline,
            "{group}/{id}: committed pipeline differs from requested topology"
        );
        Ok(())
    }

    /// Reapply a pipeline and verify the no-op action, generation and committed topology.
    pub async fn assert_noop(
        &self,
        group: &str,
        id: &str,
        request: &ReconfigureRequest,
    ) -> Result<()> {
        let before = self.details(group, id).await?;
        let generation = before
            .active_generation
            .context("missing serving generation")?;
        let outcome = self
            .client
            .pipelines()
            .reconfigure(
                group,
                id,
                request,
                &OperationOptions {
                    wait: true,
                    timeout_secs: 10,
                },
            )
            .await?;
        ensure!(
            matches!(&outcome, ReconfigureOutcome::Completed(status)
            if status.action == "noop" && status.state == PipelineRolloutState::Succeeded),
            "reapplying the committed configuration should be a successful noop: {outcome:?}"
        );
        let after = self.details(group, id).await?;
        ensure!(
            after.active_generation == Some(generation) && after.pipeline == before.pipeline,
            "noop changed the committed configuration or serving generation"
        );
        Ok(())
    }
}
