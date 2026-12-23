// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Runtime hosting for extensions declared at one configuration scope.

use crate::channel_metrics::ChannelMetricsHandle;
use crate::clock::{self, Interval};
use crate::context::ExtensionContext;
use crate::entity_context::{NodeTaskContext, instrument_with_node_context};
use crate::error::Error;
use crate::extension::ExtensionWrapper;
use crate::extension_lifecycle::{
    EXTENSION_SHUTDOWN_GRACE, ExtensionLifecycle, ExtensionTaskHost, LifecycleEvent,
    ScopeTerminalReports,
};
use crate::extension_monitor::ExtensionMetricsMonitor;
use crate::terminal_state::TerminalMetricsDeadline;
use otel_arrow_dfe_config::MetricLevel;
use otel_arrow_dfe_config::extension::ExtensionDeclarationScope;
use otel_arrow_dfe_config::policy::ResolvedPolicies;
use otel_arrow_dfe_telemetry::otel_warn;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const EXTENSION_MONITOR_TICK_INTERVAL: Duration = Duration::from_secs(1);
const EXTENSION_MONITOR_COLLECT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Effective runtime policy consumed by an extension scope host.
///
/// This projection is shared with live-control validation so policy reloads are
/// rejected only when they would change an already-running scope host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionHostRuntimePolicy {
    control_node_capacity: usize,
    pipeline_metrics: bool,
    channel_metrics_enabled: bool,
}

impl ExtensionHostRuntimePolicy {
    /// Projects the policy values used when constructing and monitoring an
    /// extension scope host.
    #[must_use]
    pub fn from_resolved(policies: &ResolvedPolicies) -> Self {
        Self {
            control_node_capacity: policies.channel_capacity.control.node,
            pipeline_metrics: policies.telemetry.pipeline_metrics,
            channel_metrics_enabled: policies.telemetry.runtime_metrics >= MetricLevel::Basic,
        }
    }

    #[must_use]
    pub(super) fn control_node_capacity(self) -> usize {
        self.control_node_capacity
    }

    #[must_use]
    fn pipeline_metrics(self) -> bool {
        self.pipeline_metrics
    }

    #[must_use]
    pub(super) fn channel_metrics_enabled(self) -> bool {
        self.channel_metrics_enabled
    }

    fn needs_independent_channel_metrics_tick(self) -> bool {
        self.channel_metrics_enabled && !self.pipeline_metrics
    }
}

pub(super) struct PreparedExtensionScopeHost {
    pub(super) context: ExtensionContext,
    pub(super) extensions: Vec<(
        ExtensionWrapper,
        otel_arrow_dfe_telemetry::registry::EntityKey,
    )>,
    pub(super) channel_metrics: Vec<ChannelMetricsHandle>,
    pub(super) runtime_policy: ExtensionHostRuntimePolicy,
}

impl PreparedExtensionScopeHost {
    pub(super) fn start(self, metrics_reporter: &MetricsReporter) -> RunningExtensionScopeHost {
        let terminal_metrics_deadline = TerminalMetricsDeadline::host_owned();
        let monitor = if self.runtime_policy.pipeline_metrics() {
            ExtensionMetricsMonitor::new(
                self.context.clone(),
                EXTENSION_MONITOR_TICK_INTERVAL,
                EXTENSION_MONITOR_COLLECT_TELEMETRY_INTERVAL,
            )
        } else {
            ExtensionMetricsMonitor::disabled(self.context.clone())
        };
        let terminal_reports = ScopeTerminalReports::default();
        let lifecycle = ExtensionLifecycle::spawn_on(
            self.extensions,
            ExtensionTaskHost::Scope(&terminal_reports),
            metrics_reporter.clone(),
            terminal_metrics_deadline.clone(),
            &self.context,
            monitor,
        );
        let channel_metrics_interval = self
            .runtime_policy
            .needs_independent_channel_metrics_tick()
            .then(|| clock::interval(EXTENSION_MONITOR_TICK_INTERVAL));
        RunningExtensionScopeHost {
            context: self.context,
            lifecycle,
            channel_metrics: self.channel_metrics,
            channel_metrics_interval,
            metrics_reporter: metrics_reporter.clone(),
            terminal_metrics_deadline,
            terminal_reports,
        }
    }
}

pub(super) struct RunningExtensionScopeHost {
    context: ExtensionContext,
    lifecycle: ExtensionLifecycle,
    channel_metrics: Vec<ChannelMetricsHandle>,
    channel_metrics_interval: Option<Interval>,
    metrics_reporter: MetricsReporter,
    terminal_metrics_deadline: TerminalMetricsDeadline,
    terminal_reports: ScopeTerminalReports,
}

async fn next_optional_interval_tick(interval: &mut Option<Interval>) {
    match interval {
        Some(interval) => {
            _ = interval.tick().await;
        }
        None => std::future::pending().await,
    }
}

pub(super) enum ScopeEvent {
    Ready(ExtensionDeclarationScope),
    Failed {
        scope: ExtensionDeclarationScope,
        error: Error,
    },
}

impl RunningExtensionScopeHost {
    async fn wait_ready(&mut self) -> Result<(), Error> {
        self.lifecycle.wait_all_spawned().await?;
        self.lifecycle.wait_all_ready().await
    }

    fn report_channel_metrics(&self, metrics_reporter: &mut MetricsReporter) {
        for metrics in &self.channel_metrics {
            if let Err(error) = metrics.report(metrics_reporter) {
                otel_warn!(
                    "extension_scope.channel_metrics.reporting_failed",
                    error = error.to_string()
                );
            }
        }
    }

    async fn shutdown(&mut self, scope: &ExtensionDeclarationScope) -> Result<(), Error> {
        self.shutdown_until(scope, clock::now() + EXTENSION_SHUTDOWN_GRACE)
            .await
    }

    async fn shutdown_until(
        &mut self,
        scope: &ExtensionDeclarationScope,
        deadline: Instant,
    ) -> Result<(), Error> {
        self.terminal_metrics_deadline.record(deadline);
        self.lifecycle
            .initiate_shutdown_until(Some("extension scope host shutdown"), deadline);
        let (timed_out, provider_error) = self.lifecycle.drain_and_abort_until_deadline().await;
        let (report_error, telemetry_guards) = self.terminal_reports.finish_until(deadline).await;

        let reporter = self.metrics_reporter.clone();
        if let Err(error) = self
            .lifecycle
            .finish_metrics_reporting_until(&reporter, deadline)
            .await
        {
            otel_warn!(
                "extension_scope.metrics.final_reporting_failed",
                error = error.to_string()
            );
        }
        crate::runtime_pipeline::report_metric_snapshots(
            &reporter,
            self.channel_metrics
                .iter()
                .flat_map(ChannelMetricsHandle::terminal_snapshots),
            "extension_scope_final",
            deadline,
        )
        .await;
        drop(telemetry_guards);
        if let Some(error) = provider_error {
            return Err(error);
        }
        if timed_out > 0 {
            return Err(Error::InternalError {
                message: format!(
                    "{scope} extension shutdown timed out; forcibly aborted {timed_out} task(s)"
                ),
            });
        }
        report_error.map_or(Ok(()), Err)
    }

    pub(super) async fn run(
        self,
        scope: ExtensionDeclarationScope,
        events: mpsc::UnboundedSender<ScopeEvent>,
        shutdown_rx: oneshot::Receiver<Instant>,
    ) -> Result<(), Error> {
        let guard = self.context.scope_telemetry_guard();
        let context =
            NodeTaskContext::new(Some(guard.handle().entity_key()), None, None, Vec::new());
        instrument_with_node_context(context, self.run_inner(scope, events, shutdown_rx)).await
    }

    async fn run_inner(
        mut self,
        scope: ExtensionDeclarationScope,
        events: mpsc::UnboundedSender<ScopeEvent>,
        mut shutdown_rx: oneshot::Receiver<Instant>,
    ) -> Result<(), Error> {
        let readiness = tokio::select! {
            deadline = &mut shutdown_rx => {
                return match deadline {
                    Ok(deadline) => self.shutdown_until(&scope, deadline).await,
                    Err(_) => self.shutdown(&scope).await,
                };
            }
            readiness = self.wait_ready() => readiness,
        };
        let mut failure_reported = false;
        match readiness {
            Ok(()) => {
                if events.send(ScopeEvent::Ready(scope.clone())).is_err() {
                    return self.shutdown(&scope).await;
                }
            }
            Err(error) => {
                failure_reported = true;
                if let Err(send_error) = events.send(ScopeEvent::Failed {
                    scope: scope.clone(),
                    error,
                }) {
                    let _ = self.shutdown(&scope).await;
                    let ScopeEvent::Failed { error, .. } = send_error.0 else {
                        unreachable!("failed readiness notification must contain an error");
                    };
                    return Err(error);
                }
            }
        }

        loop {
            tokio::select! {
                deadline = &mut shutdown_rx => {
                    return match deadline {
                        Ok(deadline) => self.shutdown_until(&scope, deadline).await,
                        Err(_) => self.shutdown(&scope).await,
                    };
                }
                event = self.lifecycle.next_event() => {
                    match event {
                        LifecycleEvent::MonitorTick(now) => {
                            let mut reporter = self.metrics_reporter.clone();
                            self.lifecycle.monitor_tick(now, &mut reporter);
                            self.report_channel_metrics(&mut reporter);
                        }
                        LifecycleEvent::Completion(Ok(Ok(()))) => {
                            unreachable!(
                                "an extension completion before host shutdown must be upgraded to an error"
                            );
                        }
                        LifecycleEvent::Completion(Ok(Err(error))) => {
                            if !failure_reported {
                                failure_reported = true;
                                if let Err(send_error) = events.send(ScopeEvent::Failed {
                                    scope: scope.clone(),
                                    error,
                                }) {
                                    let _ = self.shutdown(&scope).await;
                                    let ScopeEvent::Failed { error, .. } = send_error.0 else {
                                        unreachable!(
                                            "failed lifecycle notification must contain an error"
                                        );
                                    };
                                    return Err(error);
                                }
                            } else {
                                otel_warn!(
                                    "extension_scope.host.additional_failure",
                                    scope = scope.to_string(),
                                    error = error.to_string()
                                );
                            }
                        }
                        LifecycleEvent::Completion(Err(error)) => {
                            let error = Error::JoinTaskError {
                                is_canceled: error.is_cancelled(),
                                is_panic: error.is_panic(),
                                error: error.to_string(),
                            };
                            if !failure_reported {
                                failure_reported = true;
                                if let Err(send_error) = events.send(ScopeEvent::Failed {
                                    scope: scope.clone(),
                                    error,
                                }) {
                                    let _ = self.shutdown(&scope).await;
                                    let ScopeEvent::Failed { error, .. } = send_error.0 else {
                                        unreachable!(
                                            "failed join notification must contain an error"
                                        );
                                    };
                                    return Err(error);
                                }
                            } else {
                                otel_warn!(
                                    "extension_scope.host.additional_failure",
                                    scope = scope.to_string(),
                                    error = error.to_string()
                                );
                            }
                        }
                    }
                }
                _ = next_optional_interval_tick(&mut self.channel_metrics_interval) => {
                    let mut reporter = self.metrics_reporter.clone();
                    self.report_channel_metrics(&mut reporter);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_metrics::{
        ChannelMetricsRegistry, ChannelReceiverMetricSets, ChannelReceiverMetricsState,
        ChannelSendErrorType, ChannelSenderMetricSets, ChannelSenderMetricsState,
        ControlChannelReceiverMetricSets, ControlChannelSenderMetricSets, LocalChannelQueueDepth,
    };
    use crate::config::ExtensionConfig;
    use crate::context::ControllerContext;
    use crate::control::ExtensionControlMsg;
    use crate::extension::wrapper::{ExtensionVariant, wire_variant_telemetry};
    use crate::extension::{EffectHandler, ExtensionWrapper};
    use crate::shared::extension as shared_ext;
    use crate::terminal_state::TerminalState;
    use async_trait::async_trait;
    use otel_arrow_dfe_config::extension::ExtensionUserConfig;
    use otel_arrow_dfe_config::pipeline::telemetry::TelemetryConfig;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use otel_arrow_dfe_telemetry::{InternalTelemetrySystem, LogContext};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    fn empty_running_host() -> (InternalTelemetrySystem, RunningExtensionScopeHost) {
        let telemetry = InternalTelemetrySystem::default();
        let host = PreparedExtensionScopeHost {
            context: ControllerContext::new(telemetry.registry()).engine_extension_context(),
            extensions: Vec::new(),
            channel_metrics: Vec::new(),
            runtime_policy: ExtensionHostRuntimePolicy {
                control_node_capacity: 1,
                pipeline_metrics: false,
                channel_metrics_enabled: false,
            },
        }
        .start(&telemetry.reporter());
        (telemetry, host)
    }

    #[derive(Clone)]
    enum TestProvider {
        ExitNow,
        FailNow,
        ReadyThenFail(async_channel::Receiver<()>),
        ConfigBeforeReady,
        ShutdownError,
        ShutdownPanic,
        ShutdownAck(mpsc::Sender<()>),
        IgnoreShutdown,
        LogBeforeReady,
    }

    #[async_trait]
    impl shared_ext::Extension for TestProvider {
        async fn start(
            self: Box<Self>,
            mut control: shared_ext::ControlChannel,
            effects: EffectHandler,
        ) -> Result<TerminalState, Error> {
            match &*self {
                Self::ExitNow => return Ok(TerminalState::default()),
                Self::FailNow => return Err(Error::EmptyPipeline),
                Self::ReadyThenFail(release) => {
                    release.recv().await.expect("test releases readiness");
                    effects.signal_ready();
                    return Err(Error::EmptyPipeline);
                }
                Self::ConfigBeforeReady => {
                    assert!(matches!(
                        control.recv().await?,
                        ExtensionControlMsg::Config { .. }
                    ));
                }
                Self::LogBeforeReady => {
                    otel_warn!("test.provider.log");
                    let child =
                        tokio::task::spawn_local(crate::entity_context::inherit_node_context(
                            async { otel_warn!("test.provider.child_log") },
                        ));
                    child.await.expect("provider child task");
                }
                _ => {}
            }
            effects.signal_ready();
            assert!(matches!(
                control.recv().await?,
                ExtensionControlMsg::Shutdown { .. }
            ));
            match *self {
                Self::ConfigBeforeReady => Ok(TerminalState::default()),
                Self::ShutdownError | Self::LogBeforeReady => Err(Error::InternalError {
                    message: "provider shutdown failed".to_owned(),
                }),
                Self::ShutdownPanic => panic!("provider shutdown panic"),
                Self::ShutdownAck(ack) => {
                    ack.try_send(()).expect("shutdown observer");
                    Ok(TerminalState::default())
                }
                Self::IgnoreShutdown => std::future::pending().await,
                _ => unreachable!("startup-only providers have already returned"),
            }
        }
    }

    fn host_with_providers(
        telemetry: &InternalTelemetrySystem,
        providers: impl IntoIterator<Item = (&'static str, TestProvider)>,
    ) -> RunningExtensionScopeHost {
        let context = ControllerContext::new(telemetry.registry()).engine_extension_context();
        host_in_context(telemetry, context, providers)
    }

    fn host_in_context(
        telemetry: &InternalTelemetrySystem,
        context: ExtensionContext,
        providers: impl IntoIterator<Item = (&'static str, TestProvider)>,
    ) -> RunningExtensionScopeHost {
        let extensions = providers
            .into_iter()
            .map(|(id, provider)| {
                let handle =
                    context.extension_telemetry_handle(id.into(), ExtensionVariant::Shared);
                let key = handle.entity_key();
                let builder = ExtensionWrapper::builder(
                    id.into(),
                    Arc::new(ExtensionUserConfig::with_type(
                        "urn:test:extension:provider",
                    )),
                    &ExtensionConfig::new(id),
                )
                .background();
                let builder = match provider {
                    TestProvider::ExitNow | TestProvider::FailNow => builder,
                    _ => builder.with_readiness_probe(),
                };
                let mut bundle = builder
                    .shared(provider)
                    .with_telemetry(handle)
                    .build()
                    .expect("test provider builds");
                (bundle.take_shared().expect("shared provider"), key)
            })
            .collect();
        PreparedExtensionScopeHost {
            context,
            extensions,
            channel_metrics: Vec::new(),
            runtime_policy: ExtensionHostRuntimePolicy {
                control_node_capacity: 1,
                pipeline_metrics: false,
                channel_metrics_enabled: false,
            },
        }
        .start(&telemetry.reporter())
    }

    /// Scenario: a provider exits at spawn or signals readiness and fails while the collector is blocked.
    /// Guarantees: neither barrier admits the dead provider, the original error wins, and telemetry cleanup is bounded.
    #[tokio::test(start_paused = true)]
    async fn startup_rejects_terminated_providers_before_terminal_flush() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (release, gate) = async_channel::bounded(1);
                for provider in [
                    TestProvider::ExitNow,
                    TestProvider::FailNow,
                    TestProvider::ReadyThenFail(gate),
                ] {
                    let telemetry = InternalTelemetrySystem::default();
                    // Claim the collector but leave every flush pending.
                    let _collector = telemetry.collector().run_collection_loop();
                    let early_success = matches!(provider, TestProvider::ExitNow);
                    let after_spawn = matches!(provider, TestProvider::ReadyThenFail(_));
                    let mut host = host_with_providers(&telemetry, [("provider", provider)]);
                    let start = tokio::time::Instant::now();
                    let result = if after_spawn {
                        host.lifecycle.wait_all_spawned().await.expect("spawned");
                        let mut ready = Box::pin(host.lifecycle.wait_all_ready());
                        assert!(futures::poll!(ready.as_mut()).is_pending());
                        release.try_send(()).expect("release provider");
                        ready.await
                    } else {
                        host.wait_ready().await
                    };
                    let error = result.expect_err("a terminated provider cannot be published");
                    if early_success {
                        assert!(matches!(
                            error,
                            Error::ExtensionExitedBeforeShutdown { extension } if extension == "provider"
                        ));
                    } else {
                        assert!(matches!(error, Error::EmptyPipeline));
                    }
                    assert_eq!(tokio::time::Instant::now(), start, "no flush wait");
                    assert_eq!(telemetry.registry().entity_count(), 1);
                    tokio::time::timeout(
                        Duration::from_secs(1),
                        host.shutdown_until(
                            &ExtensionDeclarationScope::Engine,
                            start.into_std() + Duration::from_millis(50),
                        ),
                    )
                    .await
                    .expect("the host must bound blocked terminal reporting")
                    .expect("provider failure was already reported");
                    assert_eq!(telemetry.registry().entity_count(), 0);
                }
            })
            .await;
    }

    /// Scenario: a provider fails or panics on shutdown alongside a healthy peer and optionally a stuck peer.
    /// Guarantees: the host drains healthy peers and returns the original error or panic even when another task times out.
    #[tokio::test(start_paused = true)]
    async fn shutdown_preserves_provider_failure_while_draining_peers() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for (panic, stuck) in [(false, false), (true, false), (false, true)] {
                    let telemetry = InternalTelemetrySystem::default();
                    let (ack, mut observed) = mpsc::channel(1);
                    let failure = if panic {
                        TestProvider::ShutdownPanic
                    } else {
                        TestProvider::ShutdownError
                    };
                    let mut providers = vec![
                        ("failure", failure),
                        ("healthy", TestProvider::ShutdownAck(ack)),
                    ];
                    if stuck {
                        providers.push(("stuck", TestProvider::IgnoreShutdown));
                    }
                    let mut host = host_with_providers(&telemetry, providers);
                    host.wait_ready().await.expect("all providers ready");
                    let error = host
                        .shutdown_until(
                            &ExtensionDeclarationScope::Engine,
                            tokio::time::Instant::now().into_std() + Duration::from_secs(1),
                        )
                        .await
                        .expect_err("provider shutdown failure must reach the supervisor");
                    observed.try_recv().expect("healthy peer drained");
                    assert_eq!(telemetry.registry().entity_count(), 0);
                    if panic {
                        assert!(matches!(error, Error::JoinTaskError { is_panic: true, .. }));
                    } else {
                        assert!(matches!(
                            error,
                            Error::InternalError { message } if message == "provider shutdown failed"
                        ));
                    }
                }
            })
            .await;
    }

    /// Scenario: a guarded active provider processes a control message before any periodic export.
    /// Guarantees: at zero unregister grace, both channel counters and the final capacity survive shutdown exactly once.
    #[tokio::test(start_paused = true)]
    async fn shutdown_exports_guarded_channel_metrics_before_unregister() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let telemetry = InternalTelemetrySystem::default();
                let registry = telemetry.registry();
                let context = ControllerContext::new(registry.clone()).engine_extension_context();
                let mut bundle = ExtensionWrapper::builder(
                    "provider".into(),
                    Arc::new(ExtensionUserConfig::with_type(
                        "urn:test:extension:provider",
                    )),
                    &ExtensionConfig::with_control_channel_capacity("provider", 2),
                )
                .active()
                .with_readiness_probe()
                .shared(TestProvider::ConfigBeforeReady)
                .build()
                .expect("active provider builds");
                let mut channels = ChannelMetricsRegistry::default();
                let extension = wire_variant_telemetry(
                    bundle.take_shared().expect("shared provider"),
                    "provider".into(),
                    ExtensionVariant::Shared,
                    &context,
                    &mut channels,
                    true,
                );
                extension
                    .0
                    .extension_control_sender()
                    .expect("active control channel")
                    .send(ExtensionControlMsg::Config {
                        config: serde_json::Value::Null,
                    })
                    .await
                    .expect("queue configuration");
                let mut host = PreparedExtensionScopeHost {
                    context,
                    extensions: vec![extension],
                    channel_metrics: channels.into_handles(),
                    runtime_policy: ExtensionHostRuntimePolicy {
                        control_node_capacity: 2,
                        pipeline_metrics: false,
                        channel_metrics_enabled: true,
                    },
                }
                .start(&telemetry.reporter());
                let collector =
                    tokio::task::spawn_local(telemetry.collector().run_collection_loop());
                host.wait_ready()
                    .await
                    .expect("provider received configuration");
                assert!(registry.drain_metric_export_batch().is_empty());
                host.shutdown(&ExtensionDeclarationScope::Engine)
                    .await
                    .expect("host drains");
                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector stopped")
                        .is_cancelled()
                );

                let batch = registry.drain_metric_export_batch();
                let value = |set, field| {
                    batch
                        .metric_sets
                        .iter()
                        .filter(|metrics| metrics.descriptor.name == set)
                        .flat_map(|metrics| metrics.descriptor.metrics.iter().zip(&metrics.values))
                        .filter(|(descriptor, _)| descriptor.name == field)
                        .map(|(_, value)| value.to_u64_lossy())
                        .sum::<u64>()
                };
                assert_eq!(value("channel.sender", "messages"), 1);
                assert_eq!(value("channel.receiver", "messages"), 1);
                assert_eq!(value("channel.receiver", "capacity"), 2);
                assert_eq!(registry.metric_set_count(), 0);
                assert_eq!(registry.entity_count(), 0);
            })
            .await;
    }

    fn host_with_pending_channel_metrics() -> (InternalTelemetrySystem, RunningExtensionScopeHost) {
        let config = TelemetryConfig {
            reporting_channel_size: 1,
            ..TelemetryConfig::default()
        };
        let telemetry = InternalTelemetrySystem::new(
            &config,
            config.reporting_interval,
            TelemetryRegistryHandle::new(),
            None,
            Default::default(),
            LogContext::new,
            None,
        )
        .expect("telemetry initializes");
        let context = ControllerContext::new(telemetry.registry()).engine_extension_context();
        let entity = context.register_extension_entity("provider".into(), ExtensionVariant::Shared);
        let registry = telemetry.registry();
        let mut sender = ChannelSenderMetricsState::new(ChannelSenderMetricSets::Control(
            ControlChannelSenderMetricSets {
                messages: registry
                    .register_metric_set_with_measurement_attributes_for_entity(entity),
                failures: registry
                    .register_metric_set_with_measurement_attributes_for_entity(entity),
            },
        ));
        sender.record_send_ok(None);
        sender.record_send_error(None, ChannelSendErrorType::Full);
        let mut receiver = ChannelReceiverMetricsState::new(
            ChannelReceiverMetricSets::Control(ControlChannelReceiverMetricSets {
                metrics: context.register_metric_set_for_entity(entity),
            }),
            2,
            LocalChannelQueueDepth::default(),
        );
        for _ in 0..3 {
            receiver.record_recv_ok(None);
        }
        let host = PreparedExtensionScopeHost {
            context,
            extensions: Vec::new(),
            channel_metrics: vec![
                ChannelMetricsHandle::LocalSender(Rc::new(RefCell::new(sender))),
                ChannelMetricsHandle::LocalReceiver(Rc::new(RefCell::new(receiver))),
            ],
            runtime_policy: ExtensionHostRuntimePolicy {
                control_node_capacity: 1,
                pipeline_metrics: false,
                channel_metrics_enabled: true,
            },
        }
        .start(&telemetry.reporter());
        (telemetry, host)
    }

    /// Scenario: a one-slot metrics queue is full at shutdown and its collector resumes within grace.
    /// Guarantees: deferred channel counters and final gauges are aggregated exactly once before the host exits.
    #[tokio::test(start_paused = true)]
    async fn shutdown_retries_deferred_channel_metrics() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (telemetry, mut host) = host_with_pending_channel_metrics();
                let reporter = telemetry.reporter();
                let collection_loop = telemetry.collector().run_collection_loop();
                let deadline = tokio::time::Instant::now().into_std() + Duration::from_secs(5);
                let mut blocker = Box::pin(reporter.flush_until(deadline));
                assert!(futures::poll!(blocker.as_mut()).is_pending());
                host.report_channel_metrics(&mut reporter.clone());
                let mut shutdown =
                    Box::pin(host.shutdown_until(&ExtensionDeclarationScope::Engine, deadline));
                assert!(futures::poll!(shutdown.as_mut()).is_pending());
                let collector = tokio::task::spawn_local(collection_loop);
                tokio::time::timeout(Duration::from_secs(5), shutdown)
                    .await
                    .expect("shutdown remains bounded")
                    .expect("host shuts down");
                blocker.await.expect("queued flush completes");
                let mut messages = 0;
                let mut failures = 0;
                let mut capacity = 0;
                telemetry.registry().visit_current_metrics(|_, _, metrics| {
                    for (field, value) in metrics {
                        match field.name {
                            "messages" => messages += value.to_u64_lossy(),
                            "failures" => failures += value.to_u64_lossy(),
                            "capacity" => capacity += value.to_u64_lossy(),
                            _ => {}
                        }
                    }
                });
                assert_eq!((messages, failures, capacity), (5, 1, 2));
                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector stopped")
                        .is_cancelled()
                );
            })
            .await;
    }

    /// Scenario: the collector stalls beyond grace or stops with channel counters still pending.
    /// Guarantees: final channel reporting honors the existing absolute deadline and never hangs host teardown.
    #[tokio::test(start_paused = true)]
    async fn shutdown_channel_reporting_is_bounded_when_collector_unavailable() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for stopped in [false, true] {
                    let (telemetry, mut host) = host_with_pending_channel_metrics();
                    let reporter = telemetry.reporter();
                    let collection_loop = telemetry.collector().run_collection_loop();
                    let deadline =
                        tokio::time::Instant::now().into_std() + Duration::from_millis(30);
                    let mut blocker = Box::pin(reporter.flush_until(deadline));
                    assert!(futures::poll!(blocker.as_mut()).is_pending());
                    let collection_loop = if stopped {
                        drop(collection_loop);
                        None
                    } else {
                        Some(collection_loop)
                    };
                    tokio::time::timeout(
                        Duration::from_secs(1),
                        host.shutdown_until(&ExtensionDeclarationScope::Engine, deadline),
                    )
                    .await
                    .expect("unavailable metrics must not hang shutdown")
                    .expect("host tasks drained");
                    assert_eq!(host.terminal_metrics_deadline.get(), deadline);
                    drop(collection_loop);
                }
            })
            .await;
    }

    /// Scenario: an early provider failure uses a metrics fallback before its host begins shutdown.
    /// Guarantees: that local fallback does not constrain the host's later phase deadline.
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_phase_does_not_inherit_pre_shutdown_metrics_fallback() {
        let telemetry = InternalTelemetrySystem::default();
        let prepared = PreparedExtensionScopeHost {
            context: ControllerContext::new(telemetry.registry()).engine_extension_context(),
            extensions: Vec::new(),
            channel_metrics: Vec::new(),
            runtime_policy: ExtensionHostRuntimePolicy {
                control_node_capacity: 1,
                pipeline_metrics: false,
                channel_metrics_enabled: false,
            },
        };
        tokio::task::LocalSet::new()
            .run_until(async {
                let collector =
                    tokio::task::spawn_local(telemetry.collector().run_collection_loop());
                let mut host = prepared.start(&telemetry.reporter());
                let reporter_deadline = host.terminal_metrics_deadline.clone();
                let early_failure_deadline = reporter_deadline.get();
                let shutdown_deadline = early_failure_deadline + EXTENSION_SHUTDOWN_GRACE;
                host.shutdown_until(&ExtensionDeclarationScope::Engine, shutdown_deadline)
                    .await
                    .expect("host shutdown should complete");
                assert_eq!(
                    reporter_deadline.get(),
                    shutdown_deadline,
                    "remaining providers must not inherit a pre-shutdown failure's cutoff"
                );
                reporter_deadline.record(shutdown_deadline + Duration::from_secs(1));
                assert_eq!(reporter_deadline.get(), shutdown_deadline);
                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector should run until stopped")
                        .is_cancelled()
                );
            })
            .await;
    }

    /// Scenario: the supervisor drops its readiness event receiver before an empty host reports ready.
    /// Guarantees: the host treats the lost observer as shutdown and exits cleanly without waiting for cancellation.
    #[tokio::test(flavor = "current_thread")]
    async fn readiness_observer_drop_stops_host() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (telemetry, host) = empty_running_host();
                let collector =
                    tokio::task::spawn_local(telemetry.collector().run_collection_loop());
                let (events_tx, events_rx) = mpsc::unbounded_channel();
                drop(events_rx);
                let (_shutdown_tx, shutdown_rx) = oneshot::channel();

                host.run(ExtensionDeclarationScope::Engine, events_tx, shutdown_rx)
                    .await
                    .expect("lost readiness observer should trigger clean shutdown");

                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector should run until stopped")
                        .is_cancelled()
                );
            })
            .await;
    }

    /// Scenario: the supervisor disappears before a host can report a provider's readiness failure.
    /// Guarantees: the original error reaches the joiner and healthy peers drain without a shutdown signal.
    #[tokio::test(start_paused = true)]
    async fn lost_failure_observer_preserves_error_and_drains_peers() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let telemetry = InternalTelemetrySystem::default();
                let (ack, mut observed) = mpsc::channel(1);
                let host = host_with_providers(
                    &telemetry,
                    [
                        ("healthy", TestProvider::ShutdownAck(ack)),
                        ("failed", TestProvider::FailNow),
                    ],
                );
                let (events_tx, events_rx) = mpsc::unbounded_channel();
                drop(events_rx);
                let (_shutdown_tx, shutdown_rx) = oneshot::channel();
                let result = host
                    .run(ExtensionDeclarationScope::Engine, events_tx, shutdown_rx)
                    .await;
                assert!(matches!(result, Err(Error::EmptyPipeline)), "{result:?}");
                observed.try_recv().expect("healthy peer drained");
                assert_eq!(telemetry.registry().entity_count(), 0);
            })
            .await;
    }

    /// Scenario: an empty host reports ready and its shutdown sender is then dropped.
    /// Guarantees: channel closure is treated as an ordinary host shutdown after readiness.
    #[tokio::test(flavor = "current_thread")]
    async fn dropped_shutdown_sender_stops_ready_host() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (telemetry, host) = empty_running_host();
                let collector =
                    tokio::task::spawn_local(telemetry.collector().run_collection_loop());
                let (events_tx, mut events_rx) = mpsc::unbounded_channel();
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                let host_task = tokio::task::spawn_local(host.run(
                    ExtensionDeclarationScope::Engine,
                    events_tx,
                    shutdown_rx,
                ));

                assert!(matches!(
                    events_rx.recv().await,
                    Some(ScopeEvent::Ready(ExtensionDeclarationScope::Engine))
                ));
                drop(shutdown_tx);
                host_task
                    .await
                    .expect("host task should join")
                    .expect("closed shutdown sender should stop the host");

                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector should run until stopped")
                        .is_cancelled()
                );
            })
            .await;
    }

    /// Scenario: runtime channel metrics use their independent periodic interval.
    /// Guarantees: the optional interval helper completes a configured tick instead of remaining pending.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn optional_channel_metrics_interval_ticks_when_enabled() {
        let mut interval = Some(clock::interval(Duration::from_secs(1)));
        tokio::time::advance(Duration::from_secs(1)).await;
        next_optional_interval_tick(&mut interval).await;
    }

    /// Scenario: a provider ignores shutdown beyond the host's absolute deadline.
    /// Guarantees: host shutdown forcibly aborts the task and reports the named scope timeout.
    #[tokio::test(start_paused = true)]
    async fn shutdown_reports_non_terminating_extension_timeout() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let telemetry = InternalTelemetrySystem::default();
                let mut host = host_with_providers(
                    &telemetry,
                    [("non-terminating", TestProvider::IgnoreShutdown)],
                );
                host.wait_ready()
                    .await
                    .expect("extension should report ready");
                let collector =
                    tokio::task::spawn_local(telemetry.collector().run_collection_loop());

                let error = host
                    .shutdown_until(
                        &ExtensionDeclarationScope::Engine,
                        tokio::time::Instant::now().into_std() + Duration::from_millis(20),
                    )
                    .await
                    .expect_err("non-terminating extension should exceed shutdown grace");
                assert!(matches!(
                    error,
                    Error::InternalError { ref message }
                        if message.contains("extension shutdown timed out")
                            && message.contains("forcibly aborted 1 task(s)")
                ));

                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector should run until stopped")
                        .is_cancelled()
                );
            })
            .await;
    }

    /// Scenario: lifecycle metrics are disabled while runtime channel metrics
    /// remain enabled for an extension scope host.
    /// Guarantees: channel metrics receive an independent periodic reporting
    /// tick instead of being silently disabled with lifecycle metrics.
    #[test]
    fn channel_metrics_tick_is_independent_from_pipeline_metrics() {
        let runtime_only = ExtensionHostRuntimePolicy {
            control_node_capacity: 1,
            pipeline_metrics: false,
            channel_metrics_enabled: true,
        };
        let all_metrics = ExtensionHostRuntimePolicy {
            control_node_capacity: 1,
            pipeline_metrics: true,
            channel_metrics_enabled: true,
        };
        let no_metrics = ExtensionHostRuntimePolicy {
            control_node_capacity: 1,
            pipeline_metrics: false,
            channel_metrics_enabled: false,
        };

        assert!(runtime_only.needs_independent_channel_metrics_tick());
        assert!(!all_metrics.needs_independent_channel_metrics_tick());
        assert!(!no_metrics.needs_independent_channel_metrics_tick());
    }

    /// Scenario: engine and group hosts stop before their queued provider and host logs are read.
    /// Guarantees: same-ID declarations remain distinguishable until handoff, then release all keys.
    #[test]
    fn provider_logs_carry_declaration_identity_for_duplicate_ids() {
        use otel_arrow_dfe_config::observed_state::SendPolicy;
        use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
        use otel_arrow_dfe_telemetry::event::{ObservedEvent, ObservedEventReporter};
        use otel_arrow_dfe_telemetry::tracing_init::{ProviderSetup, TracingSetup};

        // Parallel lifecycle tests use the same tracing callsites. A thread-local
        // subscriber does not isolate their process-wide interest cache.
        const CHILD: &str = "OTAP_SCOPE_LOG_IDENTITY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "extension::scope::host::tests::provider_logs_carry_declaration_identity_for_duplicate_ids",
                ])
                .env(CHILD, "1")
                .output()
                .expect("run isolated provider log test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "isolated provider log test: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let telemetry = InternalTelemetrySystem::default();
        let registry = telemetry.registry();
        let controller = ControllerContext::new(registry.clone());
        let config = otel_arrow_dfe_config::engine::OtelDataflowSpec::from_yaml(
            r#"
version: otel_dataflow/v1
extensions:
  auth: {type: "urn:test:extension:provider"}
groups:
  tenant:
    extensions:
      auth: {type: "urn:test:extension:provider"}
    pipelines: {}
"#,
        )
        .unwrap();
        let log_entities = super::super::retain_log_entities(&controller, &config);
        let (sender, receiver) = flume::bounded(64);
        let setup = TracingSetup::new(
            ProviderSetup::InternalAsync {
                reporter: ObservedEventReporter::new(SendPolicy::default(), sender),
            },
            LogLevel::default(),
            || {
                crate::entity_context::node_entity_key()
                    .into_iter()
                    .collect()
            },
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut observed = Vec::new();
        setup.with_subscriber(|| {
            runtime.block_on(tokio::task::LocalSet::new().run_until(async {
                let collector =
                    tokio::task::spawn_local(telemetry.collector().run_collection_loop());
                for (scope, context) in [
                    (
                        ExtensionDeclarationScope::Engine,
                        controller.engine_extension_context(),
                    ),
                    (
                        ExtensionDeclarationScope::PipelineGroup("tenant".into()),
                        controller.pipeline_group_extension_context("tenant".into()),
                    ),
                ] {
                    let host = host_in_context(
                        &telemetry,
                        context,
                        [("auth", TestProvider::LogBeforeReady)],
                    );
                    let (tx, mut events) = mpsc::unbounded_channel();
                    let (stop, rx) = oneshot::channel();
                    let task = tokio::task::spawn_local(host.run(scope, tx, rx));
                    let wait = Duration::from_secs(30);
                    let event = tokio::time::timeout(wait, events.recv()).await.unwrap();
                    assert!(matches!(event, Some(ScopeEvent::Ready(_))));
                    stop.send(Instant::now() + wait).unwrap();
                    let result = tokio::time::timeout(wait, task).await.unwrap().unwrap();
                    assert!(matches!(result, Err(Error::InternalError { .. })));
                }
                for event in receiver.try_iter() {
                    let ObservedEvent::Log(event) = event else {
                        continue;
                    };
                    let name = event.record.callsite().name();
                    if !name.starts_with("test.provider.")
                        && !matches!(
                            name,
                            "extension.task.error" | "extension.shutdown.task.error"
                        )
                    {
                        continue;
                    }
                    assert_eq!(event.record.context.len(), 1, "{name}");
                    let attrs = registry
                        .visit_entity(event.record.context[0], |attrs| {
                            attrs
                                .iter_attributes()
                                .map(|(key, value)| (key, value.to_string_value()))
                                .collect::<std::collections::HashMap<_, _>>()
                        })
                        .expect("log entity is registered");
                    if name == "extension.shutdown.task.error" {
                        assert!(!attrs.contains_key("extension.id"));
                    } else {
                        assert_eq!(attrs["extension.id"], "auth");
                    }
                    observed.push((
                        name,
                        attrs["scope.kind"].clone(),
                        attrs["pipeline.group.id"].clone(),
                    ));
                }
                collector.abort();
                assert!(
                    collector
                        .await
                        .expect_err("collector should run until stopped")
                        .is_cancelled()
                );
            }));
        });
        drop(log_entities);
        assert_eq!(registry.entity_count(), 0);
        observed.sort();
        let expected: Vec<_> = [
            "extension.shutdown.task.error",
            "extension.task.error",
            "test.provider.child_log",
            "test.provider.log",
        ]
        .into_iter()
        .flat_map(|name| {
            [
                (name, "engine".to_owned(), String::new()),
                (name, "group".to_owned(), "tenant".to_owned()),
            ]
        })
        .collect();
        assert_eq!(observed, expected);
    }
}
