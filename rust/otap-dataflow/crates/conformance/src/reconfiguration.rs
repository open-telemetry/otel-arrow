// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Engine-wide checks for rejected updates, no-ops and failed replacements.
use super::{
    fixture_session::{FixtureSession, http_probe, output_path},
    pipeline_node,
};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::{
    Error,
    operations::OperationOptions,
    pipelines::{PipelineRolloutState, ReconfigureOutcome},
};
use otel_arrow_dfe_validation::deployment::Engine;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use wiremock::MockServer;

/// Keep the fixture services alive until the engine has flushed its exit-time profile.
/// A check borrows the deployment so an early return cannot skip shutdown.
pub(super) async fn run(
    engine: &Engine,
    check: impl AsyncFnOnce(&FixtureSession, &MockServer) -> Result<()>,
) -> Result<()> {
    let server = pipeline_node::services().await;
    let session = FixtureSession::start(engine, None, &server, |_, _| {}).await?;
    let result = check(&session, &server).await;
    session.finish(result).await
}

/// Hold the candidate's first OAuth request until the observer has delivered.
/// This separate deployment avoids adding a dependency or minimum rollout time
/// to the component being tested. The scenario deadline bounds all socket I/O.
pub(super) async fn observer_continuity(
    session: &FixtureSession,
    server: &MockServer,
) -> Result<()> {
    let gate = TcpListener::bind(("127.0.0.1", 0)).await?;
    let mut candidate = session.original.clone();
    candidate["extensions"] = json!({"auth": {
        "type": "extension:oauth2_client_auth",
        "config": {
            "token_url": format!("http://{}/token/add", gate.local_addr()?),
            "client_id": "fixture", "client_secret": "fixture-secret"
        }
    }});
    candidate["nodes"]["out"] = json!({
        "type": "exporter:otlp_http",
        "config": {"endpoint":server.uri(), "client_pool_size":1, "http":{}},
        "capabilities": {"bearer_token_provider":"auth"}
    });
    let request = serde_json::from_value(json!({"pipeline":candidate, "stepTimeoutSecs":30}))?;
    let pipelines = session.engine.client().pipelines();
    let outcome = pipelines
        .reconfigure("default", "main", &request, &OperationOptions::default())
        .await?;
    let ReconfigureOutcome::Accepted(status) = outcome else {
        anyhow::bail!("expected a pending replacement, got {outcome:?}");
    };
    let id = &status.rollout_id;
    let (mut token, _) = tokio::time::timeout(std::time::Duration::from_secs(12), gate.accept())
        .await
        .context("candidate did not request a token during startup")??;
    observe_while_running(
        async || {
            Ok(pipelines
                .rollout_status("default", "main", id)
                .await?
                .context("missing controlled rollout")?
                .state)
        },
        async || session.observer("during-replacement").await,
    )
    .await?;

    // Forward the held request to the ordinary token fixture. The connection
    // may close with the reply or stay open for HTTP keep-alive until commit.
    let mut upstream = TcpStream::connect(server.address()).await?;
    let commit = session
        .engine
        .wait_for_rollout("default", "main", id, &request);
    tokio::pin!(commit);
    tokio::select! {
        result = &mut commit => result?,
        forwarded = tokio::io::copy_bidirectional(&mut token, &mut upstream) => {
            let _ = forwarded?;
            commit.await?;
        }
    }
    session.observer("after-replacement").await?;
    http_probe(
        server,
        session.input,
        "after-commit",
        Some(("authorization", Some("Bearer add"))),
    )
    .await
}

/// Both samples refer to the same rollout ID. Delivery after commit cannot
/// establish progress while that replacement was running.
async fn observe_while_running(
    state: impl AsyncFn() -> Result<PipelineRolloutState>,
    observe: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    let before = state().await?;
    ensure!(
        before == PipelineRolloutState::Running,
        "rollout was {before:?} before observer delivery"
    );
    observe().await?;
    let after = state().await?;
    ensure!(
        after == PipelineRolloutState::Running,
        "rollout was {after:?} after observer delivery"
    );
    Ok(())
}

/// Commit a new output, submit invalid updates, and verify that traffic still reaches
/// the committed output with the same serving generation.
pub(super) async fn rejected_update(session: &FixtureSession, _server: &MockServer) -> Result<()> {
    let mut committed = session.original.clone();
    committed["nodes"]["out"]["config"]["path"] =
        json!(output_path(session.directory.path(), "committed"));
    let _ = session.rollout(&committed, "before-rejection").await?;
    session
        .probe(session.input, "committed", "before-rejection", None)
        .await?;
    assert_rejection(session, "committed").await
}

/// Reapply the active graph as a no-op, then force a replacement to fail at startup
/// on an occupied port. Check the retained graph, generation and delivery on both pipelines.
pub(super) async fn reconfiguration_consistency(
    session: &FixtureSession,
    _server: &MockServer,
) -> Result<()> {
    session.noop(&session.original).await?;
    session
        .probe(session.input, "main", "after-noop", None)
        .await?;
    let before = session.engine.details("default", "main").await?;
    let mut candidate = session.original.clone();
    // Session owns this bound listener until after the rollout reaches a terminal state.
    candidate["nodes"]["input"]["config"]["protocol"]["tcp"]["listening_addr"] =
        json!(format!("127.0.0.1:{}", session.add_listener.port));
    let request = serde_json::from_value(json!({
        "pipeline": candidate, "stepTimeoutSecs": 3, "drainTimeoutSecs": 3
    }))?;
    let result = session
        .engine
        .client()
        .pipelines()
        .reconfigure(
            "default",
            "main",
            &request,
            &OperationOptions {
                wait: true,
                timeout_secs: 15,
            },
        )
        .await?;
    ensure!(
        matches!(&result, ReconfigureOutcome::Failed(status)
        if status.state == PipelineRolloutState::Failed && status.action == "replace"),
        "expected the accepted replacement to fail and roll back: {result:?}"
    );
    let after = session.engine.details("default", "main").await?;
    ensure!(
        after.pipeline == before.pipeline && after.active_generation == before.active_generation,
        "candidate startup failure changed the committed pipeline or generation"
    );
    session
        .probe(session.input, "main", "after-candidate-failure", None)
        .await?;
    session.observer("observer-after-candidate-failure").await
}

/// Reject an invalid edge via the pipeline API and startup-only changes via full-config reconciliation.
async fn assert_rejection(session: &FixtureSession, committed_prefix: &str) -> Result<()> {
    let before = session.engine.details("default", "main").await?;
    let mut invalid = serde_json::to_value(&before.pipeline)?;
    invalid["connections"]
        .as_array_mut()
        .context("connections")?
        .push(json!({"from":"missing","to":"out"}));
    let request = serde_json::from_value(json!({"pipeline": invalid}))?;
    let result = session
        .engine
        .client()
        .pipelines()
        .reconfigure("default", "main", &request, &OperationOptions::default())
        .await;
    ensure!(
        matches!(result, Err(Error::AdminOperation { status: 422, .. })),
        "unexpected invalid topology result {result:?}"
    );
    // The SDK currently exposes pipeline rollouts, but no full-config reconciliation method.
    let http = reqwest::Client::new();
    let config_url = format!("{}/api/v1/config", session.engine.admin_url());
    let committed: Value = http
        .get(&config_url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut interval = committed.clone();
    interval["engine"]["telemetry"]["reporting_interval"] = json!("47s");
    let mut observability = committed.clone();
    let mut out = session.original["nodes"]["out"].clone();
    out["config"]["path"] = json!(output_path(session.directory.path(), "observability"));
    observability["engine"]["observability"]["pipeline"] = json!({
        "nodes":{
            "telemetry":{"type":"receiver:internal_telemetry", "config":{"signals":["metrics"],"metrics":{"interval":"1s"}}},
            "out":out
        },
        "connections":[{"from":"telemetry","to":"out"}]
    });
    for (setting, desired) in [
        ("reporting interval", interval),
        ("observability pipeline", observability),
    ] {
        let response = http
            .post(format!("{config_url}/reconcile"))
            .json(&json!({"config":desired}))
            .send()
            .await?;
        let status = response.status();
        let diagnostic = response.json::<Value>().await?;
        ensure!(
            status == 422 && diagnostic["kind"] == "unsupported_mutation",
            "expected a startup-owned mutation rejection for {setting}, received {status}: {diagnostic}"
        );
    }
    let retained: Value = http
        .get(&config_url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        retained == committed,
        "rejection changed committed configuration"
    );
    let after = session.engine.details("default", "main").await?;
    ensure!(
        before.active_generation == after.active_generation && before.pipeline == after.pipeline,
        "rejection changed the active pipeline"
    );
    session
        .probe(session.input, committed_prefix, "after-rejection", None)
        .await?;
    session.observer("observer-after-rejection").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Scenario: an observer marker is buffered until the candidate commits.
    /// Guarantees: only delivery bracketed by running states counts as continuity.
    #[tokio::test]
    async fn observer_delivery_must_precede_commit() {
        use PipelineRolloutState::{Running, Succeeded};
        let committed = Cell::new(false);
        let state = async || Ok(if committed.get() { Succeeded } else { Running });
        observe_while_running(state, async || Ok(())).await.unwrap();
        let late = observe_while_running(state, async || {
            committed.set(true);
            Ok(())
        })
        .await
        .unwrap_err();
        assert!(late.to_string().contains("after observer delivery"));
        let completed = observe_while_running(state, async || Ok(()))
            .await
            .unwrap_err();
        assert!(completed.to_string().contains("before observer delivery"));
    }
}
