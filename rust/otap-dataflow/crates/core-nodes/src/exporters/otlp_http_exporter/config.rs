// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::num::NonZeroUsize;
use std::time::Duration;

use otel_arrow_dfe_config::tls::TlsReloadPolicy;
use otel_arrow_dfe_otap::otlp::exporter::default_max_in_flight;
use serde::Deserialize;

use otel_arrow_dfe_otap::http::settings::HttpClientSettings;

/// Configuration for OTLP HTTP Exporter
#[derive(Debug, Deserialize)]
#[serde(try_from = "ConfigInput")]
pub struct Config {
    /// Configuration for the HTTP client that will be used by this exporter
    pub http: HttpClientSettings,

    /// Explicit polling interval, or none for startup/reconfiguration-only TLS.
    pub tls_reload_interval: Option<Duration>,

    /// The endpoint to which the exporter will send OTLP HTTP requests. This should include the
    /// scheme, host and port, but not the paths (/v1/logs) as these will be appended to requests
    /// automatically for each batch of signals depending on the signal type.
    ///
    /// Example: "http://localhost:4318" or "https://otel-collector:4318"
    pub endpoint: String,

    /// The target URL to send trace data to, including the path. If this setting is present the
    /// endpoint setting is ignored for traces.
    ///
    /// Example: https://example.com:4318/v1/traces
    pub traces_endpoint: Option<String>,

    /// The target URL to send metric data to, including the path. If this setting is present the
    /// endpoint setting is ignored for metrics.
    ///
    /// Example: https://example.com:4318/v1/metrics
    pub metrics_endpoint: Option<String>,

    /// The target URL to send log data to, including the path. If this setting is present the
    /// endpoint setting is ignored for logs.
    ///
    /// Example: https://example.com:4318/v1/logs
    pub logs_endpoint: Option<String>,

    /// Maximum allowed size for the body of OTLP HTTP responses. This is used to prevent unbounded
    /// memory usage when receiving responses from the OTLP server. If a response exceeds this size,
    /// the exporter will consider processing of the batch to be unsuccessful. default = 10 MiB
    #[serde(default = "default_max_response_body_length")]
    pub max_response_body_length: usize,

    /// The size of the pool of HTTP clients to use for sending export requests. This allows for
    /// multiple concurrent connections to the OTLP server, which can help with load balancing when
    /// there are multiple receiver instances running on the same port (using SO_REUSEPORT).
    pub client_pool_size: NonZeroUsize,

    /// Maximum number of concurrent in-flight export requests.
    #[serde(default = "default_max_in_flight")]
    pub max_in_flight: usize,
}

#[derive(Deserialize)]
struct ConfigInput {
    http: serde_json::Map<String, serde_json::Value>,
    endpoint: String,
    traces_endpoint: Option<String>,
    metrics_endpoint: Option<String>,
    logs_endpoint: Option<String>,
    #[serde(default = "default_max_response_body_length")]
    max_response_body_length: usize,
    client_pool_size: NonZeroUsize,
    #[serde(default = "default_max_in_flight")]
    max_in_flight: usize,
}

impl TryFrom<ConfigInput> for Config {
    type Error = String;

    fn try_from(mut input: ConfigInput) -> Result<Self, Self::Error> {
        // Inspect explicit settings before defaults hide legacy/new conflicts.
        let mut policy = TlsReloadPolicy::Disabled {};
        if let Some(tls) = input
            .http
            .get_mut("tls")
            .and_then(serde_json::Value::as_object_mut)
            && let Some(reload) = tls.remove("reload")
        {
            for legacy in ["reload_interval", "watch_client_ca"] {
                if tls.contains_key(legacy) {
                    return Err(format!(
                        "http.tls.reload cannot be combined with explicitly supplied http.tls.{legacy}"
                    ));
                }
            }
            policy = serde_json::from_value(reload)
                .map_err(|error| format!("invalid http.tls.reload: {error}"))?;
        }
        let tls_reload_interval = policy.poll_interval()?;
        if tls_reload_interval.is_some() {
            for (signal, endpoint) in [
                ("logs", input.logs_endpoint.as_ref()),
                ("metrics", input.metrics_endpoint.as_ref()),
                ("traces", input.traces_endpoint.as_ref()),
            ] {
                let endpoint = endpoint.unwrap_or(&input.endpoint);
                if reqwest::Url::parse(endpoint)
                    .map_err(|error| error.to_string())?
                    .scheme()
                    != "https"
                {
                    return Err(format!(
                        "http.tls.reload.mode: poll requires an https:// {signal} endpoint"
                    ));
                }
            }
        }
        let http = serde_json::from_value(serde_json::Value::Object(input.http))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            http,
            tls_reload_interval,
            endpoint: input.endpoint,
            traces_endpoint: input.traces_endpoint,
            metrics_endpoint: input.metrics_endpoint,
            logs_endpoint: input.logs_endpoint,
            max_response_body_length: input.max_response_body_length,
            client_pool_size: input.client_pool_size,
            max_in_flight: input.max_in_flight,
        })
    }
}

fn default_max_response_body_length() -> usize {
    10 * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Scenario: reload is omitted, disabled, or explicitly polling while legacy intervals vary.
    /// Guarantees: historical zero/null/positive values stay accepted without enabling polling.
    #[test]
    fn reload_policy_preserves_legacy_acceptance_and_requires_opt_in() {
        for tls in [
            json!({}),
            json!({"reload_interval": null}),
            json!({"reload_interval": "0s"}),
            json!({"reload_interval": "1s"}),
            json!({"reload": {"mode": "disabled"}}),
        ] {
            let config: Config = serde_json::from_value(json!({"http": {"tls": tls}, "endpoint": "http://localhost:4318", "client_pool_size": 1})).unwrap();
            assert_eq!(config.tls_reload_interval, None);
        }
        for (reload, interval) in [
            (json!({"mode": "poll"}), Duration::from_secs(300)),
            (
                json!({"mode": "poll", "interval": "20ms"}),
                Duration::from_millis(20),
            ),
        ] {
            let config: Config = serde_json::from_value(json!({"http": {"tls": {"reload": reload}}, "endpoint": "https://localhost:4318", "client_pool_size": 1})).unwrap();
            assert_eq!(config.tls_reload_interval, Some(interval));
        }
    }

    /// Scenario: explicit policies contain malformed intervals, unknown fields, or legacy conflicts.
    /// Guarantees: config load rejects ambiguous or invalid intent, including explicit null and false.
    #[test]
    fn reload_policy_rejects_invalid_settings_and_explicit_conflicts() {
        for reload in [
            json!(null),
            json!({}),
            json!({"mode": "unknown"}),
            json!({"mode": "poll", "interval": "0s"}),
            json!({"mode": "poll", "interval": null}),
            json!({"mode": "poll", "interval": "-1s"}),
            json!({"mode": "poll", "interval": "bad"}),
            json!({"mode": "poll", "extra": true}),
            json!({"mode": "disabled", "interval": "1s"}),
        ] {
            assert!(serde_json::from_value::<Config>(json!({"http": {"tls": {"reload": reload}}, "endpoint": "https://localhost:4318", "client_pool_size": 1})).is_err());
        }
        for mode in ["disabled", "poll"] {
            for (legacy, value) in [
                ("reload_interval", json!(null)),
                ("reload_interval", json!("0s")),
                ("reload_interval", json!("1s")),
                ("watch_client_ca", json!(false)),
            ] {
                let mut tls = json!({"reload": {"mode": mode}});
                tls[legacy] = value;
                let error = serde_json::from_value::<Config>(json!({"http": {"tls": tls}, "endpoint": "https://localhost:4318", "client_pool_size": 1})).unwrap_err();
                assert!(error.to_string().contains("cannot be combined"));
            }
        }
    }

    /// Scenario: polling targets plaintext, scheme-less, or mixed signal endpoints with missing files.
    /// Guarantees: all effective targets require HTTPS before TLS I/O, without inferring TLS from a port.
    #[test]
    fn polling_requires_https_for_every_effective_endpoint() {
        for reload in [
            json!({"mode": "poll"}),
            json!({"mode": "poll", "interval": "1s"}),
        ] {
            for endpoint in ["http://localhost:443", "localhost:443"] {
                for field in [
                    "endpoint",
                    "logs_endpoint",
                    "metrics_endpoint",
                    "traces_endpoint",
                ] {
                    let mut input = json!({"endpoint": "https://localhost:4318", "http": {"tls": {"cert_file": "/missing/client.crt", "reload": reload}}, "client_pool_size": 1});
                    input[field] = json!(endpoint);
                    assert!(super::super::validate_config(&input).is_err());
                }
            }
        }
        let input = json!({"endpoint": "http://unused:4318", "logs_endpoint": "https://localhost/logs", "metrics_endpoint": "https://localhost/metrics", "traces_endpoint": "https://localhost/traces", "http": {"tls": {"reload": {"mode": "poll"}}}, "client_pool_size": 1});
        super::super::validate_config(&input).unwrap();
    }
}
