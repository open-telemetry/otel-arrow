// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Transport-independent OTLP exporter utilities.

use crate::metrics::{CompletedExporterAttempt, ExporterAttempt};
use futures::stream::{FuturesUnordered, StreamExt};
use otel_arrow_dfe_config::SignalType;
use pin_project_lite::pin_project;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Default maximum number of concurrent in-flight export requests.
#[must_use]
pub const fn default_max_in_flight() -> usize {
    5
}

pin_project! {
    /// Keeps the original attempt accessible while the transport future is opaque.
    pub struct InFlightExport<Fut> {
        attempt: Option<ExporterAttempt>,
        #[pin]
        future: Fut,
    }
}

impl<Fut> InFlightExport<Fut> {
    /// Pairs a request with its instrumentation until it completes or is cancelled.
    ///
    /// The future returns a closure that classifies its result using the original
    /// attempt. Until then the queue owns the attempt, including any measured
    /// sizes and start time, without boxing the transport future.
    pub fn new(attempt: ExporterAttempt, future: Fut) -> Self {
        Self {
            attempt: Some(attempt),
            future,
        }
    }
}

impl<Fut, Finish, Output> Future for InFlightExport<Fut>
where
    Fut: Future<Output = Finish>,
    Finish: FnOnce(ExporterAttempt) -> Output,
{
    type Output = Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Output> {
        let this = self.project();
        this.future
            .poll(cx)
            .map(|finish| finish(this.attempt.take().expect("attempt completed only once")))
    }
}

/// FIFO-ish wrapper around in-flight export requests.
pub struct InFlightExports<Fut> {
    futures: FuturesUnordered<InFlightExport<Fut>>,
}

impl<Fut> InFlightExports<Fut> {
    /// Creates an empty in-flight export queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            futures: FuturesUnordered::new(),
        }
    }

    /// Returns the number of in-flight exports.
    pub fn len(&self) -> usize {
        self.futures.len()
    }

    /// Returns whether there are no in-flight exports.
    pub fn is_empty(&self) -> bool {
        self.futures.is_empty()
    }

    /// Adds an export request to the queue.
    pub fn push(&mut self, export: InFlightExport<Fut>) {
        self.futures.push(export);
    }

    /// Returns a future that resolves once the next export finishes.
    pub fn next_completion<Output>(&mut self) -> impl Future<Output = Option<Output>> + '_
    where
        InFlightExport<Fut>: Future<Output = Output>,
    {
        self.futures.next()
    }

    /// Cancels the remaining requests and accounts for each original attempt once.
    pub fn fail_pending(
        mut self,
        mut record_timeout: impl FnMut(SignalType, CompletedExporterAttempt<(), ()>),
    ) {
        for export in Pin::new(&mut self.futures).iter_pin_mut() {
            let attempt = export.project().attempt.take().expect("pending attempt");
            let signal = attempt.signal();
            let error = attempt.failed(());
            record_timeout(signal, attempt.complete(Err(error)));
        }
    }
}

impl<Fut> Default for InFlightExports<Fut> {
    fn default() -> Self {
        Self::new()
    }
}
