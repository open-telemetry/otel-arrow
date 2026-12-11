// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Errors for the controller crate.

use miette::Diagnostic;
use otel_arrow_dfe_config::TopicName;
use otel_arrow_dfe_config::policy::CoreAllocation;
use otel_arrow_dfe_config::topic::TopicBackendKind;

/// Errors that can occur in the controller crate.
#[derive(thiserror::Error, Debug, Diagnostic)]
pub enum Error {
    /// A controller worker could still emit output after the console shutdown budget.
    #[error("Controller workers did not finish within the console shutdown deadline{detail}", detail = source.as_ref().map(|e| format!("; {e}")).unwrap_or_default())]
    WorkerShutdownTimeout {
        /// Preserve an earlier run error when worker teardown also times out.
        #[source]
        source: Option<Box<Error>>,
    },

    /// Startup could not establish the configured stable state root.
    #[error(transparent)]
    StateDirectory(#[from] otel_arrow_dfe_engine::state_dir::StateDirectoryError),

    /// A collection of errors that occurred during parsing or validating the configuration.
    #[error("Invalid configuration: {errors:?}")]
    InvalidConfiguration {
        /// A list of errors that occurred during parsing or validating the configuration.
        #[related]
        errors: Vec<otel_arrow_dfe_config::error::Error>,
    },

    /// An error originating from the admin module.
    #[error("Admin module error: {0}")]
    AdminError(#[from] otel_arrow_dfe_admin::error::Error),

    /// Observed state module error.
    #[error("Observed state error: {0}")]
    ObservedStateError(#[from] otel_arrow_dfe_state::error::Error),

    /// Telemetry system error.
    #[error("Telemetry error: {0}")]
    TelemetryError(#[from] otel_arrow_dfe_telemetry::error::Error),

    /// Memory limiter configuration or runtime initialization error.
    #[error("Memory limiter error: {message}")]
    MemoryLimiterError {
        /// Human-readable error message.
        message: String,
    },

    /// A configured controller extension has no registered factory.
    #[error("Controller extension `{extension_id}` of type `{extension_type}` is not registered")]
    ControllerExtensionNotRegistered {
        /// Configured extension instance identifier.
        extension_id: String,
        /// Configured extension type URN.
        extension_type: String,
    },

    /// A controller extension failed during synchronous startup.
    #[error("Controller extension `{extension_id}` failed to start: {source}")]
    ControllerExtensionStartError {
        /// Configured extension instance identifier.
        extension_id: String,
        /// Underlying extension error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    /// A controller extension task returned an error.
    #[error("Controller extension `{extension_id}` failed: {source}")]
    ControllerExtensionRuntimeError {
        /// Configured extension instance identifier.
        extension_id: String,
        /// Underlying extension error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    /// Pipeline runtime error.
    #[error("Pipeline runtime error: {source}")]
    PipelineRuntimeError {
        /// The underlying engine error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>, // ToDo : Use a more specific error type if possible
    },

    /// A console writer stopped on an I/O error and queued output was abandoned.
    ///
    /// Reported through the run result because a dead writer may have no console
    /// stream left to report on: stderr is gone and stdout may carry records.
    #[error("Console output writer failed; {frames_pending} accepted frame(s) were not written")]
    ConsoleOutputWriterFailed {
        /// Frames the writer accepted but never wrote.
        frames_pending: u64,
    },

    /// The run failed and a console writer also abandoned queued output.
    ///
    /// The engine failure stays the displayed cause because it is the actionable
    /// one, while the console loss remains visible instead of being dropped.
    #[error(
        "{source}; additionally, a console writer failed with {frames_pending} accepted frame(s) not written"
    )]
    RunFailedWithConsoleOutputLoss {
        /// Frames the writer accepted but never wrote.
        frames_pending: u64,
        /// The engine failure that ended the run.
        #[source]
        source: Box<Error>,
    },

    /// Diagnostic drops were not covered by a confirmed final metrics sample.
    #[error(
        "Console dropped {diagnostics_dropped} diagnostic(s) without a confirmed final metrics sample"
    )]
    ConsoleDiagnosticsDropped {
        /// Diagnostic frames since the last confirmed snapshot, or since run start on early failure.
        diagnostics_dropped: u64,
    },

    /// The run failed and diagnostic drops lack a confirmed final metrics sample.
    #[error(
        "{source}; additionally, {diagnostics_dropped} console diagnostic(s) lack a confirmed final metrics sample"
    )]
    RunFailedWithConsoleDiagnosticsLoss {
        /// Diagnostic frames since the last confirmed snapshot, or since run start on early failure.
        diagnostics_dropped: u64,
        /// The earlier engine or console error.
        #[source]
        source: Box<Error>,
    },

    /// A topic declaration requests a backend this runtime does not provide.
    #[error("Unsupported topic backend `{backend}` for topic `{topic}`")]
    #[diagnostic(code(data_plane::unsupported_topic_backend), url(docsrs))]
    UnsupportedTopicBackend {
        /// The declared topic name.
        topic: TopicName,
        /// The configured backend.
        backend: TopicBackendKind,
    },

    /// A topic declaration selects a mode unsupported by the chosen backend.
    #[error("Unsupported topic mode `{mode}` for topic `{topic}` on backend `{backend}`")]
    #[diagnostic(code(data_plane::unsupported_topic_mode), url(docsrs))]
    UnsupportedTopicMode {
        /// The declared topic name.
        topic: TopicName,
        /// The configured backend.
        backend: TopicBackendKind,
        /// The selected runtime mode.
        mode: String,
    },

    /// A topic declaration requests a policy not supported by the chosen backend.
    #[error("Unsupported topic policy for `{topic}` on backend `{backend}`: `{policy}={value}`")]
    #[diagnostic(code(data_plane::unsupported_topic_policy), url(docsrs))]
    UnsupportedTopicPolicy {
        /// The declared topic name.
        topic: TopicName,
        /// The configured backend.
        backend: TopicBackendKind,
        /// The unsupported policy key.
        policy: &'static str,
        /// The configured policy value.
        value: String,
    },

    /// A topic policy is incompatible with the selected runtime mode.
    #[error(
        "Topic `{topic}` policy `{policy}={value}` requires mode `{required_mode}`, but selected mode is `{selected_mode}`"
    )]
    #[diagnostic(code(data_plane::invalid_topic_policy_for_mode), url(docsrs))]
    InvalidTopicPolicyForMode {
        /// The declared topic name.
        topic: TopicName,
        /// The incompatible policy key.
        policy: &'static str,
        /// The configured policy value.
        value: String,
        /// The runtime mode required by this policy.
        required_mode: &'static str,
        /// The selected runtime mode.
        selected_mode: String,
    },

    /// A cycle was detected in the global topic wiring graph.
    #[error("Topic wiring cycle detected: {cycle:?}")]
    #[diagnostic(code(data_plane::topic_wiring_cycle_detected), url(docsrs))]
    TopicWiringCycleDetected {
        /// The cycle path, with the starting vertex repeated at the end.
        cycle: Vec<String>,
    },

    /// Failed to spawn an OS thread.
    #[error("Failed to spawn thread '{thread_name}': {source}")]
    ThreadSpawnError {
        /// Name of the thread we attempted to spawn.
        thread_name: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to enumerate available CPU cores on this platform.
    #[error("Failed to get available CPU cores (core detection unavailable on this platform)")]
    CoreDetectionUnavailable,

    /// Invalid or out-of-bounds requested CPU core ID allocation.
    #[error("Invalid core ID allocation [{alloc}]: {message}. Available core IDs: {available:?}")]
    InvalidCoreAllocation {
        /// Invalid of out-of-bounds CPU core ID allocation.
        alloc: CoreAllocation,
        /// Error message.
        message: String,
        /// The available CPU core IDs detected on this system.
        available: Vec<usize>,
    },

    /// Core affinity error.
    #[error("Failed to set core affinity for thread {thread_id} to core {core_id}: {message}")]
    CoreAffinityError {
        /// The thread ID that failed to bind.
        thread_id: usize,
        /// The core ID that we tried to bind to.
        core_id: usize,
        /// Error message.
        message: String,
    },

    /// Thread panic error with numeric thread identifier.
    #[error(
        "Thread {thread_name}(thread_id: {thread_id}, core_id: {core_id}) panicked: {panic_message}"
    )]
    ThreadPanic {
        /// The thread name that panicked.
        thread_name: String,
        /// The thread ID that panicked.
        thread_id: usize,
        /// The core ID where the thread was running.
        core_id: usize,
        /// Panic message.
        panic_message: String,
    },

    /// Thread panic error identified by thread name.
    #[error("Thread '{thread_name}' panicked: {panic_message}")]
    ThreadJoinPanic {
        /// The thread name that panicked.
        thread_name: String,
        /// Panic message.
        panic_message: String,
    },
}
