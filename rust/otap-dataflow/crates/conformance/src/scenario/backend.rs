// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! A private OTLP/HTTP sink. Recording and releasing a request are independent
//! so a check can observe engine state while an export is still in flight.

use anyhow::{Context, Result, ensure};
use axum::{Router, body::Bytes, http::StatusCode, routing::post};
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceRequest;
use prost::Message;
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinHandle,
};

/// Exactly one response policy applies to an OTLP/HTTP sink.
#[derive(Deserialize, PartialEq, Debug)]
#[serde(try_from = "Settings")]
pub enum Service {
    Accept,
    Hold,
    Responses(Vec<u16>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    kind: String,
    behavior: Option<String>,
    responses: Option<Vec<u16>>,
}

impl TryFrom<Settings> for Service {
    type Error = anyhow::Error;
    fn try_from(settings: Settings) -> Result<Self> {
        ensure!(
            settings.kind == "otlp-http",
            "expected an otlp-http service"
        );
        Ok(match (settings.behavior.as_deref(), settings.responses) {
            (None, None) => Self::Accept,
            (Some("hold-response"), None) => Self::Hold,
            (None, Some(statuses)) if !statuses.is_empty() && statuses.len() <= 32 => {
                Self::Responses(statuses)
            }
            _ => anyhow::bail!("choose hold-response or a sequence of 1 to 32 HTTP responses"),
        })
    }
}

impl Service {
    /// Each log gets the same finite sequence. Only retry recovery uses more than one status.
    pub async fn start(&self, count: usize) -> Result<Backend> {
        let responses = match self {
            Self::Responses(statuses) => statuses.repeat(count),
            _ => vec![200; count],
        };
        Backend::start(responses, *self != Self::Accept).await
    }
}

type Capture = Vec<(u16, Bytes)>;

/// A bounded capture retains the first unexpected request as evidence of duplication.
pub struct Backend {
    pub url: String,
    received: Arc<Mutex<Capture>>,
    release: watch::Sender<usize>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Backend {
    async fn start(responses: Vec<u16>, hold: bool) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let (release, gate) = watch::channel(if hold { 0 } else { usize::MAX });
        let received = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&received);
        let responses = Arc::new(responses);
        let route = post(move |body: Bytes| {
            let responses = Arc::clone(&responses);
            let mut gate = gate.clone();
            let capture = Arc::clone(&capture);
            async move {
                let (index, status) = {
                    let mut records = capture.lock().expect("capture lock");
                    let index = records.len();
                    let status = responses.get(index).copied().unwrap_or(400);
                    if index <= responses.len() {
                        records.push((status, body));
                    }
                    (index, status)
                };
                // Refusals are immediate. A scripted success waits for the
                // probe to verify that the upstream request is still pending.
                if status == 400
                    || (status == 200 && gate.wait_for(|end| index < *end).await.is_err())
                {
                    return StatusCode::BAD_REQUEST;
                }
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST)
            }
        });
        let app = Router::new().route("/v1/logs", route);
        let (stop, done) = oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = done.await;
                })
                .await
        });
        Ok(Self {
            url,
            received,
            release,
            stop: Some(stop),
            task,
        })
    }

    pub fn release(&self) {
        self.release_through(usize::MAX);
    }

    pub fn release_through(&self, requests: usize) {
        let _ = self.release.send_replace(requests);
    }

    /// Join the server after engine shutdown. Pending requests must be counted
    /// before the final comparison, even when they are late duplicates.
    pub async fn attempts(mut self) -> Result<Capture> {
        self.release();
        self.stop
            .take()
            .expect("capture shutdown")
            .send(())
            .map_err(|()| anyhow::anyhow!("OTLP capture server exited early"))?;
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut self.task)
            .await
            .context("capture shutdown timed out")?
            .context("joining OTLP capture")??;
        Ok(std::mem::take(
            &mut *self.received.lock().expect("capture lock"),
        ))
    }

    pub async fn batches(self) -> Result<Vec<ExportLogsServiceRequest>> {
        self.attempts()
            .await?
            .into_iter()
            .map(|(status, bytes)| {
                ensure!(status == 200, "unexpected HTTP {status} during capture");
                ExportLogsServiceRequest::decode(bytes).context("invalid OTLP export")
            })
            .collect()
    }

    /// A stalled backend has received a request even while its acknowledgement is held.
    pub fn requests(&self) -> usize {
        self.received.lock().expect("capture lock").len()
    }

    /// Count all log IDs, including duplicates inside a batch and across requests.
    pub async fn ids(self) -> Result<Vec<String>> {
        use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value;
        self.batches()
            .await?
            .into_iter()
            .flat_map(|batch| batch.resource_logs)
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| scope.log_records)
            .map(|log| match log.body.and_then(|body| body.value) {
                Some(any_value::Value::StringValue(id)) => Ok(id),
                _ => anyhow::bail!("expected a string record ID"),
            })
            .collect()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.release();
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_validation::deployment::wait_for;
    use serde_json::json;

    /// Scenario: a recipe selects an ambiguous, empty or oversized response policy.
    /// Guarantees: only one supported policy with a bounded sequence is admitted.
    #[test]
    fn response_policies_are_bounded() {
        let parse = serde_json::from_value::<Service>;
        for invalid in [
            json!({"kind":"otlp-grpc"}),
            json!({"kind":"otlp-http","responses":[]}),
            json!({"kind":"otlp-http","responses":vec![200;33]}),
            json!({"kind":"otlp-http","behavior":"hold-response","responses":[200]}),
        ] {
            assert!(parse(invalid).is_err());
        }
        assert!(parse(json!({"kind":"otlp-http","responses":vec![200;32]})).is_ok());
    }

    /// Scenario: one held attempt is followed by more requests than the script allows.
    /// Guarantees: capture precedes release and retains only the first unexpected body.
    #[tokio::test]
    async fn holds_ack_and_bounds_overflow() -> Result<()> {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let server = Service::Hold.start(1).await?;
        let client = reqwest::Client::new();
        let request = |body| {
            client
                .post(format!("{}/v1/logs", server.url))
                .body(body)
                .send()
        };
        let pending = request("first");
        tokio::pin!(pending);
        tokio::select! {
            biased;
            response = &mut pending => panic!("early response {response:?}"),
            ready = wait_for("held request",async || Ok(server.requests()==1)) => ready?,
        }
        server.release();
        assert_eq!(pending.await?.status(), StatusCode::OK);
        for extra in ["duplicate", "overflow"] {
            assert_eq!(request(extra).await?.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            server.attempts().await?,
            vec![
                (200, Bytes::from_static(b"first")),
                (400, Bytes::from_static(b"duplicate"))
            ]
        );
        Ok(())
    }
}
