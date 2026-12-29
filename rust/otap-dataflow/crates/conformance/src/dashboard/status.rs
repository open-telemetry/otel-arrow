// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Observe pipeline condition values and their triggering events on the status API.
use super::{STATUS, get_json, observation, timestamp};
use crate::fixture_session;
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::pipelines::{ErrorEvent, EventType, RequestEvent, SuccessEvent};
use otel_arrow_dfe_conformance_model::{
    UiSignal,
    ui::{Events, PENDING, PENDING_NOT_OBSERVED, UNHEALTHY, event_pipeline},
};
use otel_arrow_dfe_validation::deployment::{Engine, EngineSession, wait_for};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// Require running core counts, positive catalog conditions and a renderable Ready event for `main`.
pub(super) fn healthy(status: &Value, events: &Events, rows: &mut Vec<UiSignal>) -> Result<()> {
    ensure!(
        timestamp(&status["generatedAt"]),
        "invalid status timestamp"
    );
    let pipeline = &status["pipelines"]["default:main"];
    ensure!(
        pipeline["runningCores"] == 1 && pipeline["totalCores"] == 1,
        "missing running main pipeline"
    );
    let conditions = pipeline["conditions"]
        .as_array()
        .context("missing pipeline conditions")?;
    let condition_rows = rows.len();
    for kind in events.conditions.values() {
        let found = conditions
            .iter()
            .any(|c| c["type"] == *kind && c["status"] == "True");
        rows.push(UiSignal {
            consumer: "Status overlay".into(),
            signal: format!("condition {kind}"),
            result: if found {
                "observed"
            } else {
                "expected condition not observed"
            }
            .into(),
        });
    }
    ensure!(
        rows[condition_rows..]
            .iter()
            .all(|r| r.result == "observed"),
        "missing dashboard status condition"
    );
    let cores = pipeline["cores"].as_object().context("missing cores")?;
    let recent = cores
        .values()
        .filter_map(|c| c["recentEvents"].as_array())
        .flatten();
    ensure!(
        recent.map(|e| &e["Engine"]).any(|e| timestamp(&e["time"])
            && e["type"][&events.kinds["success"]] == "Ready"
            && e["message"].is_string()),
        "missing renderable Ready event"
    );
    Ok(())
}

/// HTTP can miss the interval between rollout registration and the first runtime event.
/// A later runtime event must not overwrite a malformed Pending snapshot.
#[derive(Default)]
enum Pending {
    #[default]
    AwaitingPipeline,
    Missed,
    Observed,
    Invalid(anyhow::Error),
}

impl Pending {
    fn observe(&mut self, pipeline: &Value, events: &Events) {
        if pipeline.is_null() || matches!(self, Self::Invalid(_)) {
            return;
        }
        if pipeline["totalCores"] == 1 && matches!(pipeline["runningCores"].as_u64(), Some(0 | 1)) {
            if matches!(self, Self::AwaitingPipeline) {
                *self = Self::Missed;
            }
        } else if events
            .pipeline_states
            .pending
            .matches(pipeline, &events.conditions)
        {
            *self = Self::Observed;
        } else {
            *self = Self::Invalid(anyhow::anyhow!(
                "invalid pending status: cores={}/{}, conditions={}",
                pipeline["runningCores"],
                pipeline["totalCores"],
                pipeline["conditions"]
            ));
        }
    }

    fn report(self, rows: &mut Vec<UiSignal>) -> Result<()> {
        let result = match self {
            Self::AwaitingPipeline => Err(anyhow::anyhow!("new pipeline absent from status")),
            Self::Invalid(error) => Err(error),
            Self::Observed => Ok(()),
            Self::Missed => {
                rows.push(UiSignal {
                    consumer: "Status overlay".into(),
                    signal: PENDING.into(),
                    result: PENDING_NOT_OBSERVED.into(),
                });
                return Ok(());
            }
        };
        observation(rows, "Status overlay", PENDING, result)
    }
}

/// A failed live create leaves an unowned runtime error that the controller
/// returns on exit. A startup pipeline owns its failure and waits for recovery,
/// so the test can observe the same bind error and still require a clean exit.
pub(super) async fn unhealthy(
    engine: &Engine,
    events: &Events,
    rows: &mut Vec<UiSignal>,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let occupied = TcpListener::bind(("127.0.0.1", 0))?;
    let admin = TcpListener::bind(("127.0.0.1", 0))?;
    let address = admin.local_addr()?;
    let mut broken =
        fixture_session::pipeline(occupied.local_addr()?.port(), dir.path(), "broken")?;
    // Keep the first error visible throughout the bounded status poll.
    broken["policies"] = json!({"runtime_recovery":{"initial_backoff":"30s","max_backoff":"30s"}});
    let config = json!({
        "version":"otel_dataflow/v1",
        "engine":{"http_admin":{"bind_address":address.to_string()}},
        "policies":{"resources":{"core_allocation":{"type":"core_count","count":1}}},
        "groups":{"default":{"pipelines":{"broken":broken}}}
    });
    let path = dir.path().join("engine.json");
    std::fs::write(&path, serde_json::to_vec(&config)?)?;
    let http = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    let url = Url::parse(&format!("http://{address}{STATUS}"))?;
    drop(admin);
    let session = EngineSession::start_live(engine, &path, format!("http://{address}")).await?;
    let kind = &events.kinds["error"];
    let mut error_seen = false;
    let result = wait_for(
        "unhealthy receiver and runtime error in the same snapshot",
        async || {
            let status = get_json(&http, url.clone()).await?;
            let pipeline = &status["pipelines"]["default:broken"];
            let error = observed_kind(pipeline, kind);
            error_seen |= error;
            Ok(error
                && events
                    .pipeline_states
                    .unhealthy
                    .matches(pipeline, &events.conditions))
        },
    )
    .await;
    let event = observation(
        rows,
        "Status overlay",
        &format!("default:broken {kind}"),
        error_seen
            .then_some(())
            .context("expected event not observed"),
    );
    let state = observation(rows, "Status overlay", UNHEALTHY, result);
    session.finish_with(event.and(state)).await
}

/// Validate Pending whenever it is visible during a successful live create.
/// The observer shutdown supplies the request event alongside main's ready event.
pub(super) async fn lifecycle(
    http: &Client,
    base: &Url,
    events: &Events,
    rows: &mut Vec<UiSignal>,
) -> Result<()> {
    let config = get_json(http, base.join("/api/v1/config")?).await?;
    let mut candidate = config["groups"]["default"]["pipelines"]["observer"].clone();
    candidate["nodes"]["input"]["config"]["protocol"]["tcp"]["listening_addr"] =
        json!("127.0.0.1:0");
    candidate["nodes"]["out"] = json!({"type":"exporter:noop","config":{}});
    let before = get_json(http, base.join(STATUS)?).await?;
    ensure!(
        before["pipelines"]["default:candidate"].is_null(),
        "candidate pipeline already exists"
    );
    let _ = http
        .put(base.join("/api/v1/groups/default/pipelines/candidate?wait=false")?)
        .json(&json!({"pipeline":candidate}))
        .send()
        .await?
        .error_for_status()?;

    // Sample immediately, even though the runtime may already have started.
    // Only snapshots taken after shutdown can supply the request event.
    let mut pending = Pending::default();
    let first = get_json(http, base.join(STATUS)?).await?;
    pending.observe(&first["pipelines"]["default:candidate"], events);
    let _ = http
        .post(base.join("/api/v1/groups/default/pipelines/observer/shutdown")?)
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut missing_events = events.kinds.clone();
    // The independent unhealthy deployment owns the runtime error event.
    let _ = missing_events.remove("error");
    loop {
        let status = get_json(http, base.join(STATUS)?).await?;
        let candidate = &status["pipelines"]["default:candidate"];
        pending.observe(candidate, events);
        let running = candidate["runningCores"] == 1;
        missing_events.retain(|key, kind| {
            let Some(pipeline) = event_pipeline(key) else {
                return true;
            };
            let observed = observed_kind(&status["pipelines"][pipeline], kind);
            if observed {
                rows.push(UiSignal {
                    consumer: "Status overlay".into(),
                    signal: format!("{pipeline} {kind}"),
                    result: "observed".into(),
                });
            }
            !observed
        });
        if missing_events.is_empty() && running {
            break;
        }
        if Instant::now() >= deadline {
            ensure!(running, "candidate never reached running state");
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    for (key, kind) in &missing_events {
        rows.push(UiSignal {
            consumer: "Status overlay".into(),
            signal: format!(
                "{} {kind}",
                event_pipeline(key).unwrap_or("missing trigger")
            ),
            result: "expected event not observed".into(),
        });
    }
    pending.report(rows)?;
    ensure!(
        missing_events.is_empty(),
        "expected event not observed: {missing_events:?}"
    );
    Ok(())
}

/// Match the specific lifecycle transition triggered by the fixture in a core's timestamped event history.
fn observed_kind(pipeline: &Value, kind: &str) -> bool {
    pipeline["cores"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, c)| c["recentEvents"].as_array())
        .flatten()
        .any(|e| {
            let e = &e["Engine"];
            timestamp(&e["time"])
                && e["type"].get(kind).is_some()
                && matches!(
                    EventType::deserialize(&e["type"]),
                    Ok(EventType::Request(RequestEvent::ShutdownRequested)
                        | EventType::Success(SuccessEvent::Ready)
                        | EventType::Error(ErrorEvent::RuntimeError(_)))
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_conformance_model::ui::{Inputs, SIGNAL_CATALOG};

    /// Scenario: HTTP first sees the pipeline either before or after its runtime starts.
    /// Guarantees: only a valid 0/0 snapshot earns evidence; a missed state is informational,
    /// and neither absence nor a malformed snapshot can pass as a missed transition.
    #[test]
    fn pending_evidence_depends_on_the_snapshots_received() {
        let events = Inputs::parse(SIGNAL_CATALOG).unwrap().events;
        let report = |snapshots: &[&Value]| {
            let mut pending = Pending::default();
            for snapshot in snapshots {
                pending.observe(snapshot, &events);
            }
            let mut rows = Vec::new();
            let outcome = pending.report(&mut rows);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].signal, PENDING);
            (outcome, rows.remove(0))
        };
        let runtime = json!({"runningCores": 0, "totalCores": 1});
        let mut waiting = json!({"runningCores": 0, "totalCores": 0, "conditions": [
            {"type":"Accepted","status":"Unknown","reason":"NoPipelineRuntime","message":"Waiting"},
            {"type":"Ready","status":"Unknown","reason":"NoPipelineRuntime","message":"Waiting"}
        ]});
        let (result, row) = report(&[&Value::Null, &waiting, &runtime]);
        result.unwrap();
        assert_eq!(row.result, "observed");

        let (result, row) = report(&[&Value::Null, &runtime]);
        result.unwrap();
        assert!(row.missed_pending());

        waiting["conditions"][1]["message"] = json!(" ");
        let (result, row) = report(&[&waiting, &runtime]);
        assert!(result.is_err());
        assert!(row.result.contains("invalid pending status"));
        assert!(report(&[&Value::Null]).0.is_err());
        assert!(report(&[&json!({}), &runtime]).0.is_err());
    }

    /// Scenario: an otherwise ready pipeline loses the recent-events field rendered by the overlay.
    /// Guarantees: passing health checks cannot supply missing lifecycle event evidence.
    #[test]
    fn healthy_status_requires_a_renderable_lifecycle_event() {
        let mut status = json!({"generatedAt":"2026-01-01T00:00:00Z","pipelines":{"default:main":{"runningCores":1,"totalCores":1,
            "conditions":[{"type":"Ready","status":"True"},{"type":"Accepted","status":"True"}],
            "cores":{"0":{"recentEvents":[{"Engine":{"time":"2026-01-01T00:00:00Z","type":{"Success":"Ready"},"message":"running"}}]}}}}});
        let inputs = Inputs::parse(SIGNAL_CATALOG).unwrap();
        healthy(&status, &inputs.events, &mut Vec::new()).unwrap();
        status["pipelines"]["default:main"]["cores"]["0"] = json!({"events":[]});
        assert!(healthy(&status, &inputs.events, &mut Vec::new()).is_err());
        let wrong = json!({"cores":{"0":{"recentEvents":[{"Engine":{"time":"2026-01-01T00:00:00Z","type":{"Request":"StartRequested"}}}]}}});
        assert!(!observed_kind(&wrong, "Request"));
        assert!(!observed_kind(
            &status["pipelines"]["default:main"],
            "Success"
        ));
    }
}
