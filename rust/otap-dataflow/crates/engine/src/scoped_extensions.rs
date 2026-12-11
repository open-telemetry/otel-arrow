// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Host runtime for engine-scoped and pipeline-group-scoped `Shared` extensions.
//!
//! Pipeline-scoped extensions live inside each per-core `RuntimePipeline`.
//! Engine- and group-scoped extensions instead run once per scope unit on a
//! dedicated controller-owned Tokio runtime, exporting their `Shared`
//! capabilities through [`ScopedExtensionCatalog`] so every pipeline replica in
//! scope resolves against the same underlying `Arc`-backed state.

use crate::ExtensionFactory;
use crate::capability::registry::{CapabilityRegistry, ScopedExtensionCatalog};
use crate::channel_metrics::{ChannelMetricsHandle, ChannelMetricsRegistry};
use crate::config::ExtensionConfig;
use crate::context::{ControllerContext, ExtensionContext};
use crate::error::Error;
use crate::extension::ExtensionWrapper;
use crate::extension_lifecycle::{ExtensionLifecycle, LifecycleEvent};
use crate::extension_monitor::{ExtensionHostScope, ExtensionMetricsMonitor};
use crate::runtime_pipeline::{
    EXTENSION_MONITOR_COLLECT_TELEMETRY_INTERVAL, EXTENSION_MONITOR_TICK_INTERVAL,
    finish_extension_lifecycle_metrics, report_metric_snapshots,
};
use crate::terminal_state::TerminalMetricsDeadline;
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_config::pipeline::PipelineExtensions;
use otel_arrow_dfe_config::policy::Policies;
use otel_arrow_dfe_config::{ExtensionId, MetricLevel, PipelineGroupId};
use otel_arrow_dfe_telemetry::registry::EntityKey;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::runtime::LocalRuntime;
use tokio::sync::oneshot;

const DEFAULT_SCOPED_SHUTDOWN_REASON: &str = "controller pipelines drained";

/// Prepared engine- and group-scoped `Shared` extensions ready to be spawned on
/// a dedicated controller Tokio runtime.
pub struct ScopedExtensionHost {
    catalog: ScopedExtensionCatalog,
    extensions: Vec<(
        ExtensionHostScope,
        ExtensionContext,
        ExtensionWrapper,
        EntityKey,
    )>,
    channel_metrics: Vec<ChannelMetricsHandle>,
    monitor_ctx: ExtensionContext,
    telemetry_enabled: bool,
    monitor_tick_interval: Duration,
    collect_telemetry_interval: Duration,
}

impl ScopedExtensionHost {
    /// Constructs all engine-scoped and group-scoped `Shared` extensions
    /// declared in `spec` once per scope unit.
    ///
    /// Rejects local-only extensions because engine and group scopes share one
    /// instance across per-core pipeline threads. Dual-variant extensions drop
    /// their unused `Local` variant and host only the `Shared` variant (local
    /// consumers still work transparently via `SharedAsLocal` fallback).
    pub fn build(
        spec: &OtelDataflowSpec,
        extension_factories: &HashMap<&'static str, ExtensionFactory>,
        controller_ctx: &ControllerContext,
    ) -> Result<Self, Error> {
        let mut extensions = Vec::new();
        let mut channel_metrics = ChannelMetricsRegistry::default();
        let monitor_ctx = controller_ctx.engine_extension_context();

        let engine_policies = Policies::resolve([&spec.policies]);
        let engine_channel_metrics_enabled =
            engine_policies.telemetry.runtime_metrics >= MetricLevel::Basic;
        let mut telemetry_enabled = engine_policies.telemetry.pipeline_metrics;

        let engine_layer = if spec.extensions.is_empty() {
            None
        } else {
            let (ids, registry) = build_scope_extensions(
                ExtensionHostScope::Engine,
                "engine",
                &spec.extensions,
                &monitor_ctx,
                engine_policies.channel_capacity.control.node,
                engine_channel_metrics_enabled,
                extension_factories,
                &mut channel_metrics,
                &mut extensions,
            )?;
            Some((ids, registry))
        };

        let mut group_ids: Vec<&PipelineGroupId> = spec.groups.keys().collect();
        group_ids.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));

        let mut group_layers = HashMap::new();
        for group_id in group_ids {
            let group = &spec.groups[group_id];
            if group.extensions.is_empty() {
                continue;
            }
            let group_policies = Policies::resolve(
                group
                    .policies
                    .as_ref()
                    .into_iter()
                    .chain(std::iter::once(&spec.policies)),
            );
            telemetry_enabled |= group_policies.telemetry.pipeline_metrics;
            let group_channel_metrics_enabled =
                group_policies.telemetry.runtime_metrics >= MetricLevel::Basic;
            let group_ctx = controller_ctx.group_extension_context(group_id.clone());
            let scope_label = format!("groups.{}", group_id.as_ref());
            let (ids, registry) = build_scope_extensions(
                ExtensionHostScope::Group(group_id.clone()),
                &scope_label,
                &group.extensions,
                &group_ctx,
                group_policies.channel_capacity.control.node,
                group_channel_metrics_enabled,
                extension_factories,
                &mut channel_metrics,
                &mut extensions,
            )?;
            let _ = group_layers.insert(group_id.clone(), (ids, registry));
        }

        let catalog = ScopedExtensionCatalog::new(engine_layer, group_layers);
        Ok(Self {
            catalog,
            extensions,
            channel_metrics: channel_metrics.into_handles(),
            monitor_ctx,
            telemetry_enabled,
            monitor_tick_interval: EXTENSION_MONITOR_TICK_INTERVAL,
            collect_telemetry_interval: EXTENSION_MONITOR_COLLECT_TELEMETRY_INTERVAL,
        })
    }

    /// Overrides monitor intervals for deterministic tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_monitor_intervals(
        mut self,
        tick_interval: Duration,
        collect_telemetry_interval: Duration,
    ) -> Self {
        self.monitor_tick_interval = tick_interval;
        self.collect_telemetry_interval = collect_telemetry_interval;
        self
    }

    /// Returns the immutable catalog of shared capabilities exported by all
    /// built engine- and group-scoped extensions.
    #[must_use]
    pub fn catalog(&self) -> ScopedExtensionCatalog {
        self.catalog.clone()
    }

    /// Spawns every active/background scoped extension on `local_runtime` and
    /// awaits both the spawn handshake and any opted-in readiness probes.
    ///
    /// On startup failure, any already-spawned extensions receive `Shutdown`
    /// and are drained within their bounded grace window before returning the
    /// error.
    pub fn spawn_and_await_ready(
        self,
        local_runtime: &LocalRuntime,
        metrics_reporter: MetricsReporter,
    ) -> Result<RunningScopedExtensions, Error> {
        let monitor = if self.telemetry_enabled {
            ExtensionMetricsMonitor::new(
                self.monitor_ctx,
                self.monitor_tick_interval,
                self.collect_telemetry_interval,
            )
        } else {
            ExtensionMetricsMonitor::disabled(self.monitor_ctx)
        };
        let terminal_metrics_deadline = TerminalMetricsDeadline::default();
        let mut lifecycle = ExtensionLifecycle::spawn_scoped(
            self.extensions,
            local_runtime,
            metrics_reporter.clone(),
            terminal_metrics_deadline.clone(),
            monitor,
        );

        if let Err(barrier_err) = local_runtime.block_on(lifecycle.wait_all_spawned()) {
            lifecycle.initiate_shutdown(Some("scoped extension spawn barrier failed"));
            local_runtime.block_on(lifecycle.drain_until_deadline());
            return Err(barrier_err);
        }

        if let Err(readiness_err) = local_runtime.block_on(lifecycle.wait_all_ready()) {
            lifecycle.initiate_shutdown(Some("scoped extension readiness gate failed"));
            local_runtime.block_on(lifecycle.drain_until_deadline());
            return Err(readiness_err);
        }

        Ok(RunningScopedExtensions {
            lifecycle,
            channel_metrics: self.channel_metrics,
            metrics_reporter,
            terminal_metrics_deadline,
        })
    }
}

/// Live lifecycle handle for controller-hosted engine- and group-scoped
/// extensions running on a dedicated Tokio runtime.
pub struct RunningScopedExtensions {
    lifecycle: ExtensionLifecycle,
    channel_metrics: Vec<ChannelMetricsHandle>,
    metrics_reporter: MetricsReporter,
    terminal_metrics_deadline: TerminalMetricsDeadline,
}

impl RunningScopedExtensions {
    /// Drives scoped extension lifecycle events and telemetry ticks until
    /// `shutdown_rx` fires or an active extension fails/exits prematurely.
    ///
    /// When an active extension exits prematurely, `on_runtime_error` is
    /// invoked immediately so the controller can initiate shutdown of consumer
    /// pipelines before returning the error. On every exit path, remaining
    /// extensions receive `ExtensionControlMsg::Shutdown` and are drained
    /// within the bounded shutdown grace period, followed by final telemetry
    /// flushing.
    pub async fn run_until_shutdown(
        mut self,
        mut shutdown_rx: oneshot::Receiver<String>,
        on_runtime_error: impl FnOnce(&Error),
    ) -> Result<(), Error> {
        let mut on_runtime_error = Some(on_runtime_error);
        let mut shutdown_reason = DEFAULT_SCOPED_SHUTDOWN_REASON.to_owned();

        let loop_result: Result<(), Error> = loop {
            tokio::select! {
                biased;
                res = &mut shutdown_rx => {
                    if let Ok(reason) = res
                        && !reason.is_empty()
                    {
                        shutdown_reason = reason;
                    }
                    break Ok(());
                }
                event = self.lifecycle.next_event() => {
                    match event {
                        LifecycleEvent::Completion(result) => {
                            let err = match result {
                                Ok(Ok(())) => continue,
                                Ok(Err(e)) => e,
                                Err(e) => Error::JoinTaskError {
                                    is_canceled: e.is_cancelled(),
                                    is_panic: e.is_panic(),
                                    error: e.to_string(),
                                },
                            };
                            if let Some(cb) = on_runtime_error.take() {
                                cb(&err);
                            }
                            shutdown_reason = "scoped extension runtime failure".to_owned();
                            break Err(err);
                        }
                        LifecycleEvent::MonitorTick(now) => {
                            let mut reporter = self.metrics_reporter.clone();
                            self.lifecycle.monitor_tick(now, &mut reporter);
                        }
                    }
                }
            }
        };

        self.lifecycle.initiate_shutdown(Some(&shutdown_reason));
        self.lifecycle.drain_until_deadline().await;

        finish_extension_lifecycle_metrics(
            &mut self.lifecycle,
            &self.metrics_reporter,
            self.terminal_metrics_deadline.get(),
        )
        .await;

        let channel_snapshots = self
            .channel_metrics
            .iter()
            .flat_map(ChannelMetricsHandle::terminal_snapshots);
        report_metric_snapshots(
            &self.metrics_reporter,
            channel_snapshots,
            "scoped_extensions_final",
            self.terminal_metrics_deadline.get(),
        )
        .await;

        loop_result
    }
}

#[allow(clippy::too_many_arguments)]
fn build_scope_extensions(
    host_scope: ExtensionHostScope,
    scope_label: &str,
    extensions_cfg: &PipelineExtensions,
    ext_ctx: &ExtensionContext,
    control_channel_capacity: usize,
    channel_metrics_enabled: bool,
    extension_factories: &HashMap<&'static str, ExtensionFactory>,
    channel_metrics: &mut ChannelMetricsRegistry,
    out_extensions: &mut Vec<(
        ExtensionHostScope,
        ExtensionContext,
        ExtensionWrapper,
        EntityKey,
    )>,
) -> Result<(HashSet<ExtensionId>, CapabilityRegistry), Error> {
    let mut sorted: Vec<_> = extensions_cfg.iter().collect();
    sorted.sort_unstable_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));

    let mut extension_ids = HashSet::with_capacity(sorted.len());
    let mut registry = CapabilityRegistry::new();

    for (ext_id, ext_user_config) in sorted {
        let raw_urn = ext_user_config.r#type.as_str();
        let factory = extension_factories
            .get(raw_urn)
            .ok_or_else(|| Error::UnknownExtension {
                plugin_urn: raw_urn.to_string(),
            })?;

        if let Some(caps) = factory.capabilities.as_ref()
            && caps.shared.is_empty()
        {
            return Err(Error::ConfigError(Box::new(
                otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: format!(
                        "extension '{}' ({}) at {} scope does not provide any shared capabilities; engine- and group-scoped extensions must provide a shared variant",
                        ext_id.as_ref(),
                        raw_urn,
                        scope_label
                    ),
                },
            )));
        }

        let runtime_config = ExtensionConfig::with_control_channel_capacity(
            ext_id.clone(),
            control_channel_capacity,
        );
        let mut bundle = (factory.create)(
            ext_ctx,
            ext_id.clone(),
            ext_user_config.clone(),
            &runtime_config,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?;

        // Drop any local variant before telemetry wiring so dual-variant
        // extensions only register and host their shared variant at broader scopes.
        let _ = bundle.take_local();
        if bundle.shared().is_none() {
            return Err(Error::ConfigError(Box::new(
                otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: format!(
                        "extension '{}' ({}) at {} scope does not provide a shared variant; engine- and group-scoped extensions must provide a shared implementation",
                        ext_id.as_ref(),
                        raw_urn,
                        scope_label
                    ),
                },
            )));
        }

        let entity_keys = bundle.wire_telemetry(
            ext_id.clone(),
            ext_ctx,
            channel_metrics,
            channel_metrics_enabled,
        );
        bundle
            .register_shared_into(factory.capabilities.as_ref(), &mut registry)
            .map_err(|e| Error::CapabilityRegistrationFailed {
                extension: ext_id.clone(),
                message: format!("{e}"),
            })?;

        let shared_wrapper = bundle
            .take_shared()
            .expect("shared variant verified present above");
        let entity_key = entity_keys
            .shared
            .expect("wire_telemetry mints a key for every present variant");

        let _ = extension_ids.insert(ext_id.clone());
        out_extensions.push((
            host_scope.clone(),
            ext_ctx.clone(),
            shared_wrapper,
            entity_key,
        ));
    }

    Ok((extension_ids, registry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExporterConfig, ReceiverConfig};
    use crate::control::ExtensionControlMsg;
    use crate::exporter::ExporterWrapper;
    use crate::extension::{EffectHandler, ExtensionBundle};
    use crate::local::extension as local_ext;
    use crate::receiver::ReceiverWrapper;
    use crate::shared::extension as shared_ext;
    use crate::terminal_state::TerminalState;
    use crate::testing::capability::no_op_stateless::{
        LocalNoOpStateless, NoOpStateless, SharedNoOpStateless,
    };
    use crate::{ExporterFactory, PipelineFactory, ReceiverFactory, extension_capabilities};
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_config::policy::{ChannelCapacityPolicy, TelemetryPolicy};
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const SHARED_ACTIVE_URN: &str = "urn:test:extension:scoped_shared_active";
    const LOCAL_ONLY_URN: &str = "urn:test:extension:scoped_local_only";
    const DUAL_URN: &str = "urn:test:extension:scoped_dual";
    const READY_FAIL_URN: &str = "urn:test:extension:scoped_ready_fail";
    const RUNTIME_FAIL_URN: &str = "urn:test:extension:scoped_runtime_fail";
    const RECV_URN: &str = "urn:test:receiver:scoped_dummy";
    const EXP_URN: &str = "urn:test:exporter:scoped_cap_consumer";

    static SHARED_STATE: std::sync::LazyLock<Mutex<TestHooks>> =
        std::sync::LazyLock::new(|| Mutex::new(TestHooks::default()));

    #[derive(Default)]
    struct TestHooks {
        create_count: usize,
        scope_kinds: Vec<String>,
        collect_telemetry_count: usize,
        shutdown_reasons: Vec<String>,
        observed_values: Vec<String>,
        local_spawned: bool,
    }

    fn reset_hooks() {
        *SHARED_STATE.lock().unwrap() = TestHooks::default();
    }

    fn accept_any_config(_: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error> {
        Ok(())
    }

    #[derive(Clone)]
    struct SharedActiveExt {
        tag: Arc<String>,
        instance_id: usize,
        call_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl SharedNoOpStateless for SharedActiveExt {
        fn name(&self) -> &str {
            self.tag.as_str()
        }

        fn echo(&self, _value: u64) -> u64 {
            let n = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            (self.instance_id as u64) * 100 + n as u64
        }

        async fn ping(&self) -> u64 {
            self.instance_id as u64
        }

        async fn echo_async(&self, value: String) -> String {
            value
        }
    }

    #[async_trait::async_trait]
    impl shared_ext::Extension for SharedActiveExt {
        async fn start(
            self: Box<Self>,
            mut ctrl_chan: shared_ext::ControlChannel,
            effect_handler: EffectHandler,
        ) -> Result<TerminalState, Error> {
            effect_handler.signal_ready();
            while let Ok(msg) = ctrl_chan.recv().await {
                match msg {
                    ExtensionControlMsg::CollectTelemetry { .. } => {
                        SHARED_STATE.lock().unwrap().collect_telemetry_count += 1;
                    }
                    ExtensionControlMsg::Shutdown { reason, .. } => {
                        SHARED_STATE.lock().unwrap().shutdown_reasons.push(reason);
                        break;
                    }
                    ExtensionControlMsg::Config { .. } => {}
                }
            }
            Ok(TerminalState::default())
        }
    }

    #[derive(Clone)]
    struct LocalOnlyExt;

    #[async_trait::async_trait(?Send)]
    impl LocalNoOpStateless for LocalOnlyExt {
        fn name(&self) -> &str {
            "local"
        }

        fn echo(&self, value: u64) -> u64 {
            value
        }

        async fn ping(&self) -> u64 {
            0
        }

        async fn echo_async(&self, value: String) -> String {
            value
        }
    }

    #[async_trait::async_trait(?Send)]
    impl local_ext::Extension for LocalOnlyExt {
        async fn start(
            self: Rc<Self>,
            mut ctrl_chan: local_ext::ControlChannel,
            _effect_handler: EffectHandler,
        ) -> Result<TerminalState, Error> {
            SHARED_STATE.lock().unwrap().local_spawned = true;
            while let Ok(msg) = ctrl_chan.recv().await {
                if msg.is_shutdown() {
                    break;
                }
            }
            Ok(TerminalState::default())
        }
    }

    #[derive(Clone)]
    struct DropReadinessExt;

    #[async_trait::async_trait]
    impl SharedNoOpStateless for DropReadinessExt {
        fn name(&self) -> &str {
            "ready-fail"
        }

        fn echo(&self, value: u64) -> u64 {
            value
        }

        async fn ping(&self) -> u64 {
            0
        }

        async fn echo_async(&self, value: String) -> String {
            value
        }
    }

    #[async_trait::async_trait]
    impl shared_ext::Extension for DropReadinessExt {
        async fn start(
            self: Box<Self>,
            mut ctrl_chan: shared_ext::ControlChannel,
            effect_handler: EffectHandler,
        ) -> Result<TerminalState, Error> {
            // Drop effect_handler without calling signal_ready, then wait for shutdown.
            drop(effect_handler);
            while let Ok(msg) = ctrl_chan.recv().await {
                if msg.is_shutdown() {
                    break;
                }
            }
            Ok(TerminalState::default())
        }
    }

    #[derive(Clone)]
    struct FailingRuntimeExt;

    #[async_trait::async_trait]
    impl SharedNoOpStateless for FailingRuntimeExt {
        fn name(&self) -> &str {
            "fail"
        }

        fn echo(&self, value: u64) -> u64 {
            value
        }

        async fn ping(&self) -> u64 {
            0
        }

        async fn echo_async(&self, value: String) -> String {
            value
        }
    }

    #[async_trait::async_trait]
    impl shared_ext::Extension for FailingRuntimeExt {
        async fn start(
            self: Box<Self>,
            _ctrl_chan: shared_ext::ControlChannel,
            effect_handler: EffectHandler,
        ) -> Result<TerminalState, Error> {
            effect_handler.signal_ready();
            tokio::time::sleep(Duration::from_millis(20)).await;
            Err(Error::InternalError {
                message: "simulated scoped extension crash".to_owned(),
            })
        }
    }

    struct DummyReceiver;

    #[async_trait::async_trait(?Send)]
    impl crate::local::receiver::Receiver<()> for DummyReceiver {
        async fn start(
            self: Box<Self>,
            _ctrl: crate::local::receiver::ControlChannel<()>,
            _eh: crate::local::receiver::EffectHandler<()>,
        ) -> Result<TerminalState, Error> {
            Ok(TerminalState::default())
        }
    }

    struct CapConsumerExporter;

    #[async_trait::async_trait(?Send)]
    impl crate::local::exporter::Exporter<()> for CapConsumerExporter {
        async fn start(
            self: Box<Self>,
            _inbox: crate::message::ExporterInbox<()>,
            _eh: crate::local::exporter::EffectHandler<()>,
        ) -> Result<TerminalState, Error> {
            Ok(TerminalState::default())
        }
    }

    fn create_shared_active(
        ext_ctx: &ExtensionContext,
        name: ExtensionId,
        user_config: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
        runtime_config: &ExtensionConfig,
    ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
        let mut hooks = SHARED_STATE.lock().unwrap();
        hooks.create_count += 1;
        hooks.scope_kinds.push(ext_ctx.scope_kind().to_owned());
        let instance_id = hooks.create_count;
        drop(hooks);
        let tag = user_config
            .config
            .get("tag")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default")
            .to_owned();
        let ext = SharedActiveExt {
            tag: Arc::new(tag),
            instance_id,
            call_count: Arc::new(AtomicUsize::new(0)),
        };
        ExtensionWrapper::builder(name, user_config, runtime_config)
            .active()
            .with_readiness_probe()
            .shared(ext)
            .build()
            .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            })
    }

    fn create_local_only(
        _ext_ctx: &ExtensionContext,
        name: ExtensionId,
        user_config: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
        runtime_config: &ExtensionConfig,
    ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
        ExtensionWrapper::builder(name, user_config, runtime_config)
            .active()
            .local(Rc::new(LocalOnlyExt))
            .build()
            .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            })
    }

    fn create_dual(
        ext_ctx: &ExtensionContext,
        name: ExtensionId,
        user_config: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
        runtime_config: &ExtensionConfig,
    ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
        let mut hooks = SHARED_STATE.lock().unwrap();
        hooks.create_count += 1;
        hooks.scope_kinds.push(ext_ctx.scope_kind().to_owned());
        let instance_id = hooks.create_count;
        drop(hooks);
        let ext = SharedActiveExt {
            tag: Arc::new("dual-shared".to_owned()),
            instance_id,
            call_count: Arc::new(AtomicUsize::new(0)),
        };
        ExtensionWrapper::builder(name, user_config, runtime_config)
            .active()
            .with_readiness_probe()
            .shared(ext)
            .local(Rc::new(LocalOnlyExt))
            .build()
            .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            })
    }

    fn create_ready_fail(
        _ext_ctx: &ExtensionContext,
        name: ExtensionId,
        user_config: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
        runtime_config: &ExtensionConfig,
    ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
        ExtensionWrapper::builder(name, user_config, runtime_config)
            .active()
            .with_readiness_probe()
            .shared(DropReadinessExt)
            .build()
            .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            })
    }

    fn create_runtime_fail(
        _ext_ctx: &ExtensionContext,
        name: ExtensionId,
        user_config: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
        runtime_config: &ExtensionConfig,
    ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
        ExtensionWrapper::builder(name, user_config, runtime_config)
            .active()
            .with_readiness_probe()
            .shared(FailingRuntimeExt)
            .build()
            .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            })
    }

    fn create_dummy_receiver(
        _pipeline_ctx: crate::context::PipelineContext,
        node: crate::node::NodeId,
        node_config: Arc<NodeUserConfig>,
        receiver_config: &ReceiverConfig,
        _capabilities: &crate::capability::registry::Capabilities,
    ) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
        Ok(ReceiverWrapper::local(
            DummyReceiver,
            node,
            node_config,
            receiver_config,
        ))
    }

    fn create_cap_consumer_exporter(
        _pipeline_ctx: crate::context::PipelineContext,
        node: crate::node::NodeId,
        node_config: Arc<NodeUserConfig>,
        exporter_config: &ExporterConfig,
        capabilities: &crate::capability::registry::Capabilities,
    ) -> Result<ExporterWrapper<()>, otel_arrow_dfe_config::error::Error> {
        let mode = node_config
            .config
            .get("mode")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("shared");
        let observed = if mode == "local" {
            let cap = capabilities.require_local::<NoOpStateless>().map_err(|e| {
                otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: e.to_string(),
                }
            })?;
            let token = cap.echo(0);
            format!("{}:{}:{}", cap.name(), token / 100, token % 100)
        } else {
            let cap = capabilities
                .require_shared::<NoOpStateless>()
                .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: e.to_string(),
                })?;
            let token = cap.echo(0);
            format!("{}:{}:{}", cap.name(), token / 100, token % 100)
        };
        SHARED_STATE.lock().unwrap().observed_values.push(observed);
        Ok(ExporterWrapper::local(
            CapConsumerExporter,
            node,
            node_config,
            exporter_config,
        ))
    }

    static TEST_RECEIVERS: [ReceiverFactory<()>; 1] = [ReceiverFactory {
        name: RECV_URN,
        create: create_dummy_receiver,
        context_declarations: None,
        wiring_contract: crate::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: otel_arrow_dfe_config::validation::no_config,
    }];

    static TEST_EXPORTERS: [ExporterFactory<()>; 1] = [ExporterFactory {
        name: EXP_URN,
        create: create_cap_consumer_exporter,
        context_declarations: None,
        wiring_contract: crate::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: accept_any_config,
    }];

    static TEST_EXTENSIONS: [ExtensionFactory; 5] = [
        ExtensionFactory {
            name: SHARED_ACTIVE_URN,
            description: "test shared active extension",
            documentation_url: "",
            capabilities: Some(extension_capabilities!(shared: SharedActiveExt => [NoOpStateless])),
            create: create_shared_active,
            validate_config: accept_any_config,
        },
        ExtensionFactory {
            name: LOCAL_ONLY_URN,
            description: "test local-only extension",
            documentation_url: "",
            capabilities: Some(extension_capabilities!(local: LocalOnlyExt => [NoOpStateless])),
            create: create_local_only,
            validate_config: accept_any_config,
        },
        ExtensionFactory {
            name: DUAL_URN,
            description: "test dual-variant extension",
            documentation_url: "",
            capabilities: Some(extension_capabilities!(
                (shared: SharedActiveExt, local: LocalOnlyExt) => [NoOpStateless]
            )),
            create: create_dual,
            validate_config: accept_any_config,
        },
        ExtensionFactory {
            name: READY_FAIL_URN,
            description: "test extension that drops readiness signaller",
            documentation_url: "",
            capabilities: Some(
                extension_capabilities!(shared: DropReadinessExt => [NoOpStateless]),
            ),
            create: create_ready_fail,
            validate_config: accept_any_config,
        },
        ExtensionFactory {
            name: RUNTIME_FAIL_URN,
            description: "test extension that fails at runtime",
            documentation_url: "",
            capabilities: Some(
                extension_capabilities!(shared: FailingRuntimeExt => [NoOpStateless]),
            ),
            create: create_runtime_fail,
            validate_config: accept_any_config,
        },
    ];

    static TEST_PIPELINE_FACTORY: PipelineFactory<()> =
        PipelineFactory::new(&TEST_RECEIVERS, &[], &TEST_EXPORTERS, &TEST_EXTENSIONS);

    // Serialize tests sharing `SHARED_STATE`.
    static TEST_LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));

    /// Scenario: engine-scoped and sibling group-scoped shared extensions are hosted once per scope
    /// and bound by multiple pipelines via both `require_shared` and `require_local`.
    /// Guarantees: each scope instantiates its extension exactly once, sibling groups with identical
    /// extension IDs remain isolated, `CollectTelemetry` and `Shutdown` control messages are
    /// delivered, and both shared and local-fallback consumers observe the single shared instance.
    #[test]
    fn scoped_host_shares_single_instance_per_scope_and_drives_control_lifecycle() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_hooks();

        let yaml = format!(
            r#"
version: otel_dataflow/v1
extensions:
  eng_ext:
    type: "{SHARED_ACTIVE_URN}"
    config:
      tag: engine
engine: {{}}
groups:
  g1:
    extensions:
      grp_ext:
        type: "{SHARED_ACTIVE_URN}"
        config:
          tag: group_one
    pipelines:
      p1:
        nodes:
          r:
            type: "{RECV_URN}"
          e:
            type: "{EXP_URN}"
            capabilities:
              no_op_stateless: eng_ext
        connections:
          - from: r
            to: e
      p2:
        nodes:
          r:
            type: "{RECV_URN}"
          e:
            type: "{EXP_URN}"
            config:
              mode: local
            capabilities:
              no_op_stateless: grp_ext
        connections:
          - from: r
            to: e
  g2:
    extensions:
      grp_ext:
        type: "{SHARED_ACTIVE_URN}"
        config:
          tag: group_two
    pipelines:
      p3:
        nodes:
          r:
            type: "{RECV_URN}"
          e:
            type: "{EXP_URN}"
            capabilities:
              no_op_stateless: grp_ext
        connections:
          - from: r
            to: e
"#
        );
        let spec = OtelDataflowSpec::from_yaml(&yaml).expect("spec parses");
        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry);
        let (_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);

        let host = ScopedExtensionHost::build(
            &spec,
            TEST_PIPELINE_FACTORY.get_extension_factory_map(),
            &controller_ctx,
        )
        .expect("scoped host builds")
        .with_monitor_intervals(Duration::from_millis(10), Duration::from_millis(10));
        let catalog = host.catalog();

        {
            let hooks = SHARED_STATE.lock().unwrap();
            assert_eq!(
                hooks.create_count, 3,
                "expected 1 engine + 2 group instances"
            );
            assert_eq!(hooks.scope_kinds, vec!["engine", "group", "group"]);
        }

        let rt = crate::testing::setup_test_runtime();
        let running = host
            .spawn_and_await_ready(&rt, metrics_reporter)
            .expect("scoped extensions start and pass readiness");

        // Build two pipeline replicas in g1 binding eng_ext, one in g1 binding grp_ext via local
        // fallback, and one in g2 binding g2's grp_ext.
        let build_pipeline = |group: &'static str, pipe: &'static str, core: usize| {
            let mut ctx =
                controller_ctx.pipeline_context_with(group.into(), pipe.into(), core, 2, core);
            if let Some(scoped) = catalog.for_group(&group.into()) {
                ctx.set_scoped_shared_capabilities(scoped);
            }
            let p_cfg = spec.groups[group].pipelines[pipe].clone();
            TEST_PIPELINE_FACTORY
                .build(
                    ctx,
                    p_cfg,
                    ChannelCapacityPolicy::default(),
                    TelemetryPolicy::default(),
                    Default::default(),
                    BTreeMap::new(),
                    None,
                    None,
                )
                .expect("pipeline builds with scoped capability")
        };

        let _ = build_pipeline("g1", "p1", 0);
        let _ = build_pipeline("g1", "p1", 1);
        let _ = build_pipeline("g1", "p2", 0);
        let _ = build_pipeline("g2", "p3", 0);

        {
            let hooks = SHARED_STATE.lock().unwrap();
            // Both cores of g1/p1 hit the SAME engine instance (#1), incrementing its call counter.
            assert_eq!(
                hooks.observed_values,
                vec!["engine:1:1", "engine:1:2", "group_one:2:1", "group_two:3:1"]
            );
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let runtime_error_called = Arc::new(AtomicBool::new(false));
        let cb_flag = Arc::clone(&runtime_error_called);
        let result = rt.block_on(async {
            let task =
                tokio::task::spawn_local(running.run_until_shutdown(shutdown_rx, move |_| {
                    cb_flag.store(true, Ordering::SeqCst);
                }));
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = shutdown_tx.send("test drain complete".to_owned());
            task.await.expect("host task joins")
        });
        assert!(result.is_ok(), "expected clean shutdown, got: {result:?}");
        assert!(!runtime_error_called.load(Ordering::SeqCst));

        let hooks = SHARED_STATE.lock().unwrap();
        assert!(
            hooks.collect_telemetry_count >= 3,
            "expected CollectTelemetry fan-out to active scoped extensions, got {}",
            hooks.collect_telemetry_count
        );
        assert_eq!(
            hooks.shutdown_reasons.len(),
            3,
            "all 3 active scoped extensions must receive Shutdown"
        );
        assert!(
            hooks
                .shutdown_reasons
                .iter()
                .all(|r| r == "test drain complete")
        );
    }

    /// Scenario: a local-only extension is declared at engine scope or group scope.
    /// Guarantees: `ScopedExtensionHost::build` fails fast with a config error requiring a shared
    /// variant.
    #[test]
    fn scoped_host_rejects_local_only_extensions() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_hooks();

        let yaml = format!(
            r#"
version: otel_dataflow/v1
extensions:
  bad_ext:
    type: "{LOCAL_ONLY_URN}"
engine: {{}}
groups: {{}}
"#
        );
        let spec = OtelDataflowSpec::from_yaml(&yaml).expect("spec parses");
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let err = match ScopedExtensionHost::build(
            &spec,
            TEST_PIPELINE_FACTORY.get_extension_factory_map(),
            &controller_ctx,
        ) {
            Ok(_) => panic!("local-only engine extension must be rejected"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("shared"), "unexpected error: {err}");
    }

    /// Scenario: a dual-variant (local + shared) extension is declared at engine scope.
    /// Guarantees: only the shared variant is spawned (local variant is dropped without running),
    /// and local consumers in pipelines still bind via `SharedAsLocal`.
    #[test]
    fn scoped_host_retains_only_shared_variant_for_dual_extensions() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_hooks();

        let yaml = format!(
            r#"
version: otel_dataflow/v1
extensions:
  dual_ext:
    type: "{DUAL_URN}"
engine: {{}}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          r:
            type: "{RECV_URN}"
          e:
            type: "{EXP_URN}"
            config:
              mode: local
            capabilities:
              no_op_stateless: dual_ext
        connections:
          - from: r
            to: e
"#
        );
        let spec = OtelDataflowSpec::from_yaml(&yaml).expect("spec parses");
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let (_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
        let host = ScopedExtensionHost::build(
            &spec,
            TEST_PIPELINE_FACTORY.get_extension_factory_map(),
            &controller_ctx,
        )
        .expect("dual extension builds at engine scope");
        let catalog = host.catalog();
        let rt = crate::testing::setup_test_runtime();
        let running = host
            .spawn_and_await_ready(&rt, metrics_reporter)
            .expect("shared variant passes readiness");

        let mut ctx = controller_ctx.pipeline_context_with("g1".into(), "p1".into(), 0, 1, 0);
        ctx.set_scoped_shared_capabilities(catalog.for_group(&"g1".into()).expect("engine cap"));
        let _ = TEST_PIPELINE_FACTORY
            .build(
                ctx,
                spec.groups["g1"].pipelines["p1"].clone(),
                ChannelCapacityPolicy::default(),
                TelemetryPolicy::default(),
                Default::default(),
                BTreeMap::new(),
                None,
                None,
            )
            .expect("pipeline builds via SharedAsLocal fallback");

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let _ = shutdown_tx.send("done".to_owned());
        rt.block_on(running.run_until_shutdown(shutdown_rx, |_| {}))
            .expect("clean shutdown");

        let hooks = SHARED_STATE.lock().unwrap();
        assert!(!hooks.local_spawned, "local variant must not be spawned");
        assert_eq!(hooks.observed_values, vec!["dual-shared:1:1"]);
    }

    /// Scenario: a scoped extension drops its readiness signaller without signalling ready.
    /// Guarantees: `spawn_and_await_ready` fails with `ExtensionReadinessSignallerDropped` and
    /// drains spawned tasks cleanly.
    #[test]
    fn scoped_host_surfaces_readiness_probe_failure() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_hooks();

        let yaml = format!(
            r#"
version: otel_dataflow/v1
extensions:
  unready:
    type: "{READY_FAIL_URN}"
engine: {{}}
groups: {{}}
"#
        );
        let spec = OtelDataflowSpec::from_yaml(&yaml).expect("spec parses");
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let (_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
        let host = ScopedExtensionHost::build(
            &spec,
            TEST_PIPELINE_FACTORY.get_extension_factory_map(),
            &controller_ctx,
        )
        .expect("builds");
        let rt = crate::testing::setup_test_runtime();
        let err = match host.spawn_and_await_ready(&rt, metrics_reporter) {
            Ok(_) => panic!("expected readiness failure"),
            Err(err) => err,
        };
        assert!(
            matches!(err, Error::ExtensionReadinessSignallerDropped { .. }),
            "unexpected error: {err:?}"
        );
    }

    /// Scenario: an active scoped extension fails while running alongside another healthy extension.
    /// Guarantees: `run_until_shutdown` invokes `on_runtime_error`, sends `Shutdown` to the healthy
    /// sibling extension, and returns the runtime error.
    #[test]
    fn scoped_host_invokes_error_callback_and_drains_siblings_on_runtime_failure() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_hooks();

        let yaml = format!(
            r#"
version: otel_dataflow/v1
extensions:
  healthy:
    type: "{SHARED_ACTIVE_URN}"
  crashing:
    type: "{RUNTIME_FAIL_URN}"
engine: {{}}
groups: {{}}
"#
        );
        let spec = OtelDataflowSpec::from_yaml(&yaml).expect("spec parses");
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let (_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
        let host = ScopedExtensionHost::build(
            &spec,
            TEST_PIPELINE_FACTORY.get_extension_factory_map(),
            &controller_ctx,
        )
        .expect("builds");
        let rt = crate::testing::setup_test_runtime();
        let running = host
            .spawn_and_await_ready(&rt, metrics_reporter)
            .expect("starts");

        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let cb_fired = Arc::new(AtomicBool::new(false));
        let cb_flag = Arc::clone(&cb_fired);
        let err = rt
            .block_on(running.run_until_shutdown(shutdown_rx, move |_| {
                cb_flag.store(true, Ordering::SeqCst);
            }))
            .expect_err("must surface runtime crash");
        assert!(
            err.to_string().contains("simulated scoped extension crash"),
            "unexpected error: {err}"
        );
        assert!(cb_fired.load(Ordering::SeqCst));
        let hooks = SHARED_STATE.lock().unwrap();
        assert_eq!(
            hooks.shutdown_reasons,
            vec!["scoped extension runtime failure"]
        );
    }
}
