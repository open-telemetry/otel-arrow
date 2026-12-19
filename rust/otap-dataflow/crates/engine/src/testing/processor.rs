// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Testing utilities for processors.
//!
//! These utilities are designed to make testing processors simpler by abstracting away common
//! setup and lifecycle management.

use crate::Interests;
use crate::config::ProcessorConfig;
use crate::control::{NodeControlMsg, runtime_ctrl_msg_channel};
use crate::effect_handler::SourceTagging;
use crate::error::Error;
use crate::local::message::{LocalReceiver, LocalSender};
use crate::message::{Message, Receiver, Sender};
use crate::node::{NodeWithPDataReceiver, NodeWithPDataSender};
use crate::processor::{ProcessorWrapper, ProcessorWrapperRuntime};
use crate::shared::message::{SharedReceiver, SharedSender};
use crate::testing::{CtrlMsgCounters, setup_test_runtime, test_node};
use otel_arrow_dfe_telemetry::InternalTelemetrySystem;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use std::fmt::Debug;
use std::future::Future;
use std::marker::PhantomData;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio::time::sleep;

#[cfg(any(test, feature = "test-utils"))]
pub mod running;

/// Context used during the test phase of a test.
pub struct TestContext<PData> {
    runtime: ProcessorWrapperRuntime<PData>,
    output_receiver: Option<Receiver<PData>>,
}

/// Context used during the validation phase of a test.
pub struct ValidateContext {
    counters: CtrlMsgCounters,
}

impl<PData> TestContext<PData> {
    /// Creates a new TestContext from a ProcessorWrapperRuntime.
    #[must_use]
    pub const fn new(runtime: ProcessorWrapperRuntime<PData>) -> Self {
        Self {
            runtime,
            output_receiver: None,
        }
    }

    /// Sets processor-local interests for subsequent test operations.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_node_interests(&mut self, interests: Interests) {
        match &mut self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => {
                effect_handler.core.set_node_interests(interests);
            }
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => {
                effect_handler.core.set_node_interests(interests);
            }
        }
    }

    /// Processes a new message.
    pub async fn process(&mut self, msg: Message<PData>) -> Result<(), Error> {
        match &mut self.runtime {
            ProcessorWrapperRuntime::Local {
                processor,
                effect_handler,
                ..
            } => processor.process(msg, effect_handler).await,
            ProcessorWrapperRuntime::Shared {
                processor,
                effect_handler,
                ..
            } => processor.process(msg, effect_handler).await,
        }
    }

    /// Drains and returns all messages from the test output receiver.
    pub async fn drain_pdata(&mut self) -> Vec<PData> {
        let mut emitted = Vec::new();

        if let Some(receiver) = &mut self.output_receiver {
            match receiver {
                Receiver::Local(local_receiver) => {
                    while let Ok(msg) = local_receiver.try_recv() {
                        emitted.push(msg);
                    }
                }
                Receiver::Shared(shared_receiver) => {
                    while let Ok(msg) = shared_receiver.try_recv() {
                        emitted.push(msg);
                    }
                }
            }
        }

        emitted
    }

    /// Sleeps for the specified duration.
    pub async fn sleep(&self, duration: Duration) {
        sleep(duration).await;
    }

    /// Returns the next scheduled local-control deadline, if any.
    #[must_use]
    pub fn next_local_control_deadline(&self) -> Option<Instant> {
        match &self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => effect_handler
                .core
                .local_scheduler
                .as_ref()
                .and_then(|scheduler| scheduler.next_expiry()),
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => effect_handler
                .core
                .local_scheduler
                .as_ref()
                .and_then(|scheduler| scheduler.next_expiry()),
        }
    }

    /// Pops the next due local control message using the provided logical time.
    #[must_use]
    pub fn take_due_local_control(&mut self, now: Instant) -> Option<NodeControlMsg<PData>> {
        match &mut self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => effect_handler
                .core
                .local_scheduler
                .as_ref()
                .and_then(|scheduler| scheduler.pop_due(now)),
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => effect_handler
                .core
                .local_scheduler
                .as_ref()
                .and_then(|scheduler| scheduler.pop_due(now)),
        }
    }

    /// Sets whether outgoing messages need source node tagging on the effect handler.
    pub fn set_source_tagging(&mut self, value: SourceTagging) {
        match &mut self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => {
                effect_handler.set_source_tagging(value);
            }
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => {
                effect_handler.set_source_tagging(value);
            }
        }
    }

    /// Sets the runtime control message sender on the effect handler.
    /// This is needed for processor ACK/NACK handling.
    pub fn set_runtime_ctrl_sender(
        &mut self,
        runtime_ctrl_sender: crate::control::RuntimeCtrlMsgSender<PData>,
    ) {
        match &mut self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => {
                effect_handler
                    .core
                    .set_runtime_ctrl_msg_sender(runtime_ctrl_sender);
            }
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => {
                effect_handler
                    .core
                    .set_runtime_ctrl_msg_sender(runtime_ctrl_sender);
            }
        }
    }

    /// Sets the pipeline-completion message sender on the effect handler.
    /// This is needed for processor ACK/NACK handling.
    pub fn set_pipeline_completion_sender(
        &mut self,
        pipeline_completion_sender: crate::control::PipelineCompletionMsgSender<PData>,
    ) {
        match &mut self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => {
                effect_handler
                    .core
                    .set_pipeline_completion_msg_sender(pipeline_completion_sender);
            }
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => {
                effect_handler
                    .core
                    .set_pipeline_completion_msg_sender(pipeline_completion_sender);
            }
        }
    }

    /// Returns the result of the processor's [`accept_pdata`] method.
    ///
    /// This reflects whether the processor would accept new pdata in production,
    /// where the engine checks this before delivering messages.
    ///
    /// [`accept_pdata`]: crate::local::processor::Processor::accept_pdata
    #[must_use]
    pub fn accept_pdata(&self) -> bool {
        match &self.runtime {
            ProcessorWrapperRuntime::Local { processor, .. } => processor.accept_pdata(),
            ProcessorWrapperRuntime::Shared { processor, .. } => processor.accept_pdata(),
        }
    }

    /// Latches shutdown on the processor's local scheduler, as the inbox does
    /// when it receives a `Shutdown` with a future deadline and starts
    /// draining. Pending wakeups are dropped and later `set_wakeup` calls
    /// return `WakeupError::ShuttingDown`, while pdata and Ack/Nack can still
    /// be delivered through [`Self::process`].
    #[cfg(any(test, feature = "test-utils"))]
    pub fn begin_local_shutdown(&self, now: Instant) {
        let scheduler = match &self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => {
                effect_handler.core.local_scheduler.as_ref()
            }
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => {
                effect_handler.core.local_scheduler.as_ref()
            }
        };
        if let Some(scheduler) = scheduler {
            scheduler.begin_shutdown(now);
        }
    }

    /// Pop the next scheduled wakeup from the processor's local scheduler
    /// and deliver it as a [`NodeControlMsg::Wakeup`] via [`Self::process`].
    ///
    /// Returns `Ok(true)` if a wakeup was delivered, `Ok(false)` if no
    /// wakeup was pending, or `Err` if processing the wakeup message failed.
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn fire_wakeup(&mut self) -> Result<bool, Error> {
        let wakeup = match &self.runtime {
            ProcessorWrapperRuntime::Local { effect_handler, .. } => effect_handler.pop_wakeup(),
            ProcessorWrapperRuntime::Shared { effect_handler, .. } => effect_handler.pop_wakeup(),
        };
        if let Some((slot, when, revision)) = wakeup {
            self.process(Message::Control(NodeControlMsg::Wakeup {
                slot,
                when,
                revision,
            }))
            .await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

impl ValidateContext {
    /// Returns the control message counters.
    #[must_use]
    pub fn counters(&self) -> CtrlMsgCounters {
        self.counters.clone()
    }
}

/// The name of the output that will be configured automatically on the [`ProcessorWrapper`] by
/// the [`TestRuntime`].
pub const TEST_OUT_PORT_NAME: &str = "default";

/// A test runtime for simplifying processor tests.
///
/// This structure encapsulates the common setup logic needed for testing processors,
/// including channel creation, processor instantiation, and task management.
pub struct TestRuntime<PData> {
    /// The configuration for the processor
    config: ProcessorConfig,

    /// Runtime instance
    rt: tokio::runtime::LocalRuntime,

    /// Message counter for tracking processed messages
    counter: CtrlMsgCounters,

    metrics_system: InternalTelemetrySystem,

    _pd: PhantomData<PData>,
}

/// Data and operations for the test phase of a processor.
pub struct TestPhase<PData> {
    rt: tokio::runtime::LocalRuntime,
    processor: ProcessorWrapper<PData>,
    counters: CtrlMsgCounters,
    output_receiver: Option<Receiver<PData>>,
    metrics_system: InternalTelemetrySystem,
}

/// Data and operations for the validation phase of a processor.
pub struct ValidationPhase {
    rt: tokio::runtime::LocalRuntime,
    counters: CtrlMsgCounters,
    metrics_collection_handle: JoinHandle<Result<(), otel_arrow_dfe_telemetry::error::Error>>,
}

impl<PData: Clone + Debug + 'static> Default for TestRuntime<PData> {
    fn default() -> Self {
        Self::new()
    }
}

impl<PData: Clone + Debug + 'static> TestRuntime<PData> {
    /// Creates a new test runtime with default configuration.
    #[must_use]
    pub fn new() -> Self {
        let metrics_system = InternalTelemetrySystem::default();
        let config = ProcessorConfig::new("test_processor");
        let rt = setup_test_runtime();

        Self {
            config,
            rt,
            counter: CtrlMsgCounters::new(),
            metrics_system,
            _pd: PhantomData,
        }
    }

    /// Creates a new test runtime with explicit channel capacities.
    #[must_use]
    pub fn with_channel_capacities(
        control_channel_capacity: usize,
        pdata_channel_capacity: usize,
    ) -> Self {
        let metrics_system = InternalTelemetrySystem::default();
        let config = ProcessorConfig::with_channel_capacities(
            "test_processor",
            control_channel_capacity,
            pdata_channel_capacity,
        );
        let rt = setup_test_runtime();

        Self {
            config,
            rt,
            counter: CtrlMsgCounters::new(),
            metrics_system,
            _pd: PhantomData,
        }
    }

    /// Returns the current receiver configuration.
    pub const fn config(&self) -> &ProcessorConfig {
        &self.config
    }

    /// Returns a handle to the metrics registry.
    pub fn metrics_registry(&self) -> TelemetryRegistryHandle {
        self.metrics_system.registry()
    }

    /// Returns a metrics reporter for use in the processor runtime.
    pub fn metrics_reporter(&self) -> MetricsReporter {
        self.metrics_system.reporter()
    }

    /// Returns the message counter.
    pub fn counters(&self) -> CtrlMsgCounters {
        self.counter.clone()
    }

    /// Initializes the test runtime with a processor using a non-sendable effect handler.
    pub fn set_processor(self, mut processor: ProcessorWrapper<PData>) -> TestPhase<PData> {
        // Set up test channels for the processor
        let (pdata_sender, pdata_receiver) = match &processor {
            ProcessorWrapper::Local { .. } => {
                let (sender, receiver) = otel_arrow_dfe_channel::mpsc::Channel::new(100);
                (
                    Sender::Local(LocalSender::mpsc(sender)),
                    Receiver::Local(LocalReceiver::mpsc(receiver)),
                )
            }
            ProcessorWrapper::Shared { .. } => {
                let (sender, receiver) = tokio::sync::mpsc::channel(100);
                (
                    Sender::Shared(SharedSender::mpsc(sender)),
                    Receiver::Shared(SharedReceiver::mpsc(receiver)),
                )
            }
        };

        // Set the output sender for the processor
        let _ = processor.set_pdata_sender(
            test_node(self.config().name.clone()),
            TEST_OUT_PORT_NAME.into(),
            pdata_sender,
        );

        // Set a dummy input receiver (not used in these tests since we call process directly)
        // We need this because prepare_runtime expects both to be set
        let dummy_receiver = match &processor {
            ProcessorWrapper::Local { .. } => {
                let (_, receiver) = otel_arrow_dfe_channel::mpsc::Channel::new(1);
                Receiver::Local(LocalReceiver::mpsc(receiver))
            }
            ProcessorWrapper::Shared { .. } => {
                let (_, receiver) = tokio::sync::mpsc::channel(1);
                Receiver::Shared(SharedReceiver::mpsc(receiver))
            }
        };
        let _ = processor.set_pdata_receiver(test_node(self.config().name.clone()), dummy_receiver);

        TestPhase {
            rt: self.rt,
            processor,
            counters: self.counter,
            output_receiver: Some(pdata_receiver),
            metrics_system: self.metrics_system,
        }
    }
}

impl<PData: Debug + 'static> TestPhase<PData> {
    /// Starts the test scenario by executing the provided function with the test context.
    pub fn run_test<F, Fut>(self, f: F) -> ValidationPhase
    where
        F: FnOnce(TestContext<PData>) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let metrics_reporter = self.metrics_system.reporter();
        // Spawn metrics collection loop
        let collector = self.metrics_system.collector();
        let metrics_collection_handle = self.rt.spawn_local(collector.run_collection_loop());

        // The entire scenario is run to completion before the validation phase
        self.rt.block_on(async move {
            let mut runtime = self
                .processor
                .prepare_runtime(
                    metrics_reporter,
                    Interests::empty(),
                    super::create_test_pipeline_runtime_services(),
                )
                .await
                .expect("Failed to prepare runtime");

            let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(10);
            match runtime {
                ProcessorWrapperRuntime::Local {
                    ref mut effect_handler,
                    ..
                } => {
                    effect_handler
                        .core
                        .set_runtime_ctrl_msg_sender(runtime_ctrl_msg_tx);
                }
                ProcessorWrapperRuntime::Shared {
                    ref mut effect_handler,
                    ..
                } => {
                    effect_handler
                        .core
                        .set_runtime_ctrl_msg_sender(runtime_ctrl_msg_tx);
                }
            }
            let mut context = TestContext::new(runtime);
            context.output_receiver = self.output_receiver;
            f(context).await;
        });

        // Prepare for next phase
        ValidationPhase {
            rt: self.rt,
            counters: self.counters,
            metrics_collection_handle,
        }
    }
}

impl ValidationPhase {
    /// Runs all spawned tasks to completion and executes the provided future to validate test
    /// expectations.
    ///
    /// # Type Parameters
    ///
    /// * `F` - A function that creates a future with access to the test context.
    /// * `Fut` - The future type returned by the function.
    /// * `T` - The output type of the future.
    ///
    /// # Returns
    ///
    /// The result of the provided future.
    pub fn validate<F, Fut, T>(self, future_fn: F) -> T
    where
        F: FnOnce(ValidateContext) -> Fut,
        Fut: Future<Output = T>,
    {
        let context = ValidateContext {
            counters: self.counters,
        };

        let result = self.rt.block_on(future_fn(context));
        // Finally, ensure the metrics collection loop is properly shut down
        self.metrics_collection_handle.abort();
        result
    }
}
