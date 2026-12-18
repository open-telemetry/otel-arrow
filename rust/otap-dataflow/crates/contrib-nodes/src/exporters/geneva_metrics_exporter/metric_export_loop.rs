// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::encoder::{self, Packet};
use super::otlp_to_geneva::{Config, MappingError};
use super::publishing::{
    MetricsPublisher, PrepareError, PublicationPreparation, PublishError, prepare_publication,
};
use async_trait::async_trait;
use futures::future::LocalBoxFuture;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::ConsumerEffectHandlerExtension;
use otel_arrow_dfe_engine::control::{AckMsg, NackCause, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::local::capability::auth::bearer_token_provider::BearerTokenProvider as LocalBearerTokenProvider;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_otap::http_client_auth::{
    HttpClientAuthProvider, HttpClientAuthProviderEvents,
    new_http_client_auth_provider_from_bearer_token_provider,
};
use otel_arrow_dfe_otap::metrics::{ExporterAttempt, ExporterMetrics};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use std::future::poll_fn;
use std::rc::Rc;
use std::time::Instant;

const UNSUPPORTED_SIGNAL_MESSAGE: &str = "Geneva metrics exporter accepts metrics only";
const SHUTDOWN_AT_CAPACITY_MESSAGE: &str =
    "Geneva metrics exporter shutdown deadline exhausted before publication could start";

const GENEVA_METRICS_AUTH_EVENTS: HttpClientAuthProviderEvents = HttpClientAuthProviderEvents {
    validate_header_name: |_| Ok(()),
    on_invalid: |source, error| {
        otel_warn!("geneva_metrics_exporter.auth.invalid", source = %source, error = %error);
    },
    on_stream_closed: |source| {
        otel_warn!(
            "geneva_metrics_exporter.auth.stream_closed",
            source = %source,
            message = "auth provider closed its stream; no further auth refreshes will arrive"
        );
    },
};

/// Yielding work that prepares an input or encodes its next packet.
struct InFlightWork<T> {
    data: OtapPdata,
    attempt: ExporterAttempt,
    /// The input's timeout, shared by preparation, encoding, and publication.
    deadline: tokio::time::Instant,
    future: LocalBoxFuture<'static, Result<T, PrepareError>>,
}

impl<T: 'static> InFlightWork<T> {
    fn new(
        data: OtapPdata,
        attempt: ExporterAttempt,
        deadline: tokio::time::Instant,
        work: impl Future<Output = Result<T, PrepareError>> + 'static,
    ) -> Box<Self> {
        Box::new(Self {
            data,
            attempt,
            deadline,
            future: Box::pin(async move {
                tokio::time::timeout_at(deadline, work)
                    .await
                    .unwrap_or(Err(PrepareError::DeadlineExceeded))
            }),
        })
    }
}

/// An encoded packet and the input's remaining, unencoded packets.
struct EncodedPacket {
    bytes: Vec<u8>,
    remaining: std::vec::IntoIter<Packet>,
}

struct InFlightPublication {
    data: OtapPdata,
    auth_generation: Option<u64>,
    request: LocalBoxFuture<'static, Result<(), PublishError>>,
    // Set on first poll so shutdown never starts a request after its deadline.
    started: bool,
    // Preserved across packets so splitting cannot restart the input timeout.
    deadline: tokio::time::Instant,
    attempt: ExporterAttempt,
    remaining: std::vec::IntoIter<Packet>,
}

struct CompletedPublication {
    data: OtapPdata,
    auth_generation: Option<u64>,
    deadline: tokio::time::Instant,
    remaining: std::vec::IntoIter<Packet>,
    result: Result<(), PublishError>,
}

impl InFlightPublication {
    fn complete(
        self,
        result: Result<(), PublishError>,
        metrics: &mut ExporterMetrics,
    ) -> CompletedPublication {
        let result = match result {
            Ok(()) => Ok(()),
            Err(error) if error.is_refusal() => Err(self.attempt.refused(error)),
            Err(error) => Err(self.attempt.failed(error)),
        };
        CompletedPublication {
            data: self.data,
            auth_generation: self.auth_generation,
            deadline: self.deadline,
            remaining: self.remaining,
            result: metrics.record(self.attempt.complete(result)),
        }
    }
}

type CompletionFuture = LocalBoxFuture<'static, Result<(), EngineError>>;

#[derive(Default)]
enum WorkState {
    #[default]
    Idle,
    Preparing(Box<InFlightWork<PublicationPreparation>>),
    Encoding(Box<InFlightWork<EncodedPacket>>),
    Publishing(Box<InFlightPublication>),
    Notifying(CompletionFuture),
}

enum CompletedWork {
    Preparation(
        Box<InFlightWork<PublicationPreparation>>,
        Result<PublicationPreparation, PrepareError>,
    ),
    Encoding(
        Box<InFlightWork<EncodedPacket>>,
        Result<EncodedPacket, PrepareError>,
    ),
    Publication(CompletedPublication),
}

impl WorkState {
    async fn wait(
        &mut self,
        metrics: &mut ExporterMetrics,
    ) -> Result<Option<CompletedWork>, EngineError> {
        let result = match self {
            Self::Idle => return std::future::pending().await,
            Self::Preparing(preparation) => {
                let result = preparation.future.as_mut().await;
                let Self::Preparing(preparation) = std::mem::take(self) else {
                    unreachable!("waiting for preparation preserves the preparing state");
                };
                return Ok(Some(CompletedWork::Preparation(preparation, result)));
            }
            Self::Encoding(encoding) => {
                let result = encoding.future.as_mut().await;
                let Self::Encoding(encoding) = std::mem::take(self) else {
                    unreachable!("waiting for encoding preserves the encoding state");
                };
                return Ok(Some(CompletedWork::Encoding(encoding, result)));
            }
            Self::Publishing(publication) => {
                publication.started = true;
                publication.request.as_mut().await
            }
            Self::Notifying(completion) => {
                let result = completion.as_mut().await;
                *self = Self::Idle;
                return result.map(|()| None);
            }
        };
        // Waiting only borrows the state, so cancellation preserves active work.
        let Self::Publishing(publication) = std::mem::take(self) else {
            unreachable!("waiting for a request preserves the publishing state");
        };
        Ok(Some(CompletedWork::Publication(
            publication.complete(result, metrics),
        )))
    }
}

/// Pipeline exporter that converts OTLP or native OTAP metrics to Geneva packets.
pub struct GenevaMetricsExporter {
    mapping_config: Rc<Config>,
    publisher: MetricsPublisher,
    auth: Box<dyn HttpClientAuthProvider>,
    metrics: ExporterMetrics,
}

impl GenevaMetricsExporter {
    pub(crate) fn new(
        mapping_config: Config,
        publisher: MetricsPublisher,
        token_provider: Box<dyn LocalBearerTokenProvider>,
        metrics: ExporterMetrics,
    ) -> Self {
        Self {
            mapping_config: Rc::new(mapping_config),
            publisher,
            metrics,
            auth: Box::new(new_http_client_auth_provider_from_bearer_token_provider(
                token_provider,
            )),
        }
    }

    fn ack_completion(
        effect_handler: &EffectHandler<OtapPdata>,
        data: OtapPdata,
    ) -> CompletionFuture {
        let effect_handler = effect_handler.clone();
        Box::pin(async move { effect_handler.notify_ack(AckMsg::new(data)).await })
    }

    fn nack_completion(
        effect_handler: &EffectHandler<OtapPdata>,
        nack: NackMsg<OtapPdata>,
    ) -> CompletionFuture {
        let effect_handler = effect_handler.clone();
        Box::pin(async move { effect_handler.notify_nack(nack).await })
    }

    fn refuse(
        &mut self,
        attempt: ExporterAttempt,
        nack: NackMsg<OtapPdata>,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> CompletionFuture {
        let result = Err::<(), _>(attempt.refused(()));
        _ = self.metrics.record(attempt.complete(result));
        Self::nack_completion(effect_handler, nack)
    }

    fn refuse_not_ready(
        &mut self,
        attempt: ExporterAttempt,
        data: OtapPdata,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let nack = NackMsg::new(self.auth.not_ready_reason(), data);
        WorkState::Notifying(self.refuse(attempt, nack, effect_handler))
    }

    fn fail_expired(
        &mut self,
        attempt: ExporterAttempt,
        data: OtapPdata,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let error = PrepareError::DeadlineExceeded;
        WorkState::Notifying(self.preparation_failure(attempt, error, data, effect_handler))
    }

    fn abandon_at_shutdown(
        &mut self,
        attempt: ExporterAttempt,
        nack: NackMsg<OtapPdata>,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let result = Err::<(), _>(attempt.failed(()));
        _ = self.metrics.record(attempt.complete(result));
        otel_warn!(
            "geneva_metrics_exporter.shutdown.deadline_exceeded",
            message = "work abandoned at the shutdown deadline",
            reason = %nack.reason
        );
        WorkState::Notifying(Self::nack_completion(effect_handler, nack))
    }

    fn start_publication(
        &mut self,
        mut data: OtapPdata,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let signal_type = data.signal_type();
        let mut attempt = self.metrics.attempt(signal_type);
        attempt.set_item_count_with(|| data.num_items() as u64);
        if signal_type != SignalType::Metrics {
            let nack = NackMsg::new_permanent_with_cause(
                UNSUPPORTED_SIGNAL_MESSAGE,
                data,
                NackCause::Refused,
            );
            return WorkState::Notifying(self.refuse(attempt, nack, effect_handler));
        }

        // ExporterInbox force-drains pdata during shutdown even when normal
        // admission is closed, so re-check auth before doing publication work.
        if !self.publisher.is_ready(self.auth.is_ready()) {
            return self.refuse_not_ready(attempt, data, effect_handler);
        }

        // Preparation and encoding yield periodically (#4509), so the
        // start loop can handle other work, shutdown, and the input deadline.
        // TODO: Chunk the remaining synchronous steps if they stall the pipeline:
        // OTLP normalization, OTAP transport ID decoding (needs a cooperative
        // `decode_transport_optimized_ids` in pdata), OTAP view index building
        // (`OtapMetricsView::try_from` in pdata), and dropping encoded metrics.
        let deadline = tokio::time::Instant::now() + self.publisher.timeout();
        let payload = data.payload_ref().clone();
        let config = Rc::clone(&self.mapping_config);
        // Leave the first poll to the start loop, so it checks the inbox before every chunk.
        WorkState::Preparing(InFlightWork::new(data, attempt, deadline, async move {
            prepare_publication(&payload, &config).await
        }))
    }

    fn preparation_completion(
        &mut self,
        preparation: Box<InFlightWork<PublicationPreparation>>,
        result: Result<PublicationPreparation, PrepareError>,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let InFlightWork {
            data,
            attempt,
            deadline,
            ..
        } = *preparation;
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                return WorkState::Notifying(self.preparation_failure(
                    attempt,
                    error,
                    data,
                    effect_handler,
                ));
            }
        };
        if prepared.rejected_data_points > 0 || prepared.cardinality_overflows > 0 {
            otel_warn!(
                "geneva_metrics_exporter.mapping.partial",
                rejected_data_points = prepared.rejected_data_points,
                cardinality_overflows = prepared.cardinality_overflows,
            );
        }
        if prepared.publications.is_empty() {
            self.metrics
                .record(attempt.complete::<(), ()>(Ok(())))
                .expect("successful no-op has no error");
            return WorkState::Notifying(Self::ack_completion(effect_handler, data));
        }

        // Mapping and packet splitting are shared preparation. Each encoded HTTP
        // submission below owns a separate backend attempt.
        self.start_next_publication(
            data,
            prepared.publications.into_iter(),
            deadline,
            effect_handler,
        )
    }

    fn preparation_failure(
        &mut self,
        attempt: ExporterAttempt,
        error: PrepareError,
        data: OtapPdata,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> CompletionFuture {
        let (permanent, cause) = match &error {
            PrepareError::SystemTime
            | PrepareError::DeadlineExceeded
            | PrepareError::Mapping(MappingError::ReceiveTimeOverflow)
            | PrepareError::Encoding(encoder::EncodeError::TimestampOutOfRange {
                field: "packet",
                ..
            }) => (false, NackCause::Unspecified),
            PrepareError::Mapping(MappingError::InvalidConfig(_)) => (true, NackCause::Unspecified),
            PrepareError::UnsupportedPayload
            | PrepareError::Decode(_)
            | PrepareError::Mapping(MappingError::MemoryLimit { .. })
            | PrepareError::Mapping(MappingError::InvalidUtf8(_))
            | PrepareError::Encoding(_) => (true, NackCause::Refused),
        };
        let reason = error.to_string();
        let result = if cause == NackCause::Refused {
            Err::<(), _>(attempt.refused(error))
        } else {
            Err(attempt.failed(error))
        };
        _ = self.metrics.record(attempt.complete(result));
        let nack = if permanent {
            NackMsg::new_permanent_with_cause(reason, data, cause)
        } else {
            NackMsg::new_with_cause(reason, data, cause)
        };
        Self::nack_completion(effect_handler, nack)
    }

    fn start_next_publication(
        &mut self,
        data: OtapPdata,
        mut remaining: std::vec::IntoIter<Packet>,
        deadline: tokio::time::Instant,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let Some(packet) = remaining.next() else {
            return WorkState::Notifying(Self::ack_completion(effect_handler, data));
        };
        let mut attempt = self.metrics.attempt(SignalType::Metrics);
        attempt.set_item_count_with(|| packet.metrics.len() as u64);
        if tokio::time::Instant::now() >= deadline {
            return self.fail_expired(attempt, data, effect_handler);
        }
        if !self.publisher.is_ready(self.auth.is_ready()) {
            return self.refuse_not_ready(attempt, data, effect_handler);
        }

        WorkState::Encoding(InFlightWork::new(data, attempt, deadline, async move {
            let bytes = encoder::encode(&packet).await?;
            Ok(EncodedPacket { bytes, remaining })
        }))
    }

    fn encoding_completion(
        &mut self,
        encoding: Box<InFlightWork<EncodedPacket>>,
        result: Result<EncodedPacket, PrepareError>,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let InFlightWork {
            data,
            mut attempt,
            deadline,
            ..
        } = *encoding;
        let EncodedPacket { bytes, remaining } = match result {
            Ok(encoded) => encoded,
            Err(error) => {
                return WorkState::Notifying(self.preparation_failure(
                    attempt,
                    error,
                    data,
                    effect_handler,
                ));
            }
        };
        // The input deadline may pass after encoding completes, e.g. while
        // shutdown waits for auth.
        if tokio::time::Instant::now() >= deadline {
            return self.fail_expired(attempt, data, effect_handler);
        }
        // Credentials may change while encoding yields.
        let header = self.auth.header().filter(|_| self.auth.is_ready());
        if !self.publisher.is_ready(header.is_some()) {
            return self.refuse_not_ready(attempt, data, effect_handler);
        }
        let auth_generation = header.as_ref().map(|(_, _, generation)| *generation);
        let source_auth = header.map(|(name, value, _)| (name, value));

        attempt.set_payload_size_with(|| bytes.len());
        let request = self.publisher.publish(bytes, source_auth);
        WorkState::Publishing(Box::new(InFlightPublication {
            data,
            auth_generation,
            request: Box::pin(async move {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(deadline) => Err(PublishError::DeadlineExceeded),
                    result = request => result,
                }
            }),
            started: false,
            deadline,
            attempt,
            remaining,
        }))
    }

    fn publication_completion(
        &mut self,
        publication: CompletedPublication,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let CompletedPublication {
            data,
            auth_generation,
            deadline,
            remaining,
            result,
        } = publication;

        match result {
            Ok(()) => self.start_next_publication(data, remaining, deadline, effect_handler),
            Err(error) => {
                if error.is_unauthorized()
                    && let Some(auth_generation) = auth_generation
                {
                    self.auth.invalidate(auth_generation);
                }
                let monitoring_account = &self.mapping_config.monitoring_account;
                let reason = format!(
                    "failed to publish Geneva metrics for account {monitoring_account}: {error}"
                );
                let nack = if error.is_retryable() {
                    NackMsg::new(reason, data)
                } else if error.is_refusal() {
                    NackMsg::new_permanent_with_cause(reason, data, NackCause::Refused)
                } else {
                    NackMsg::new_permanent(reason, data)
                };
                WorkState::Notifying(Self::nack_completion(effect_handler, nack))
            }
        }
    }

    /// Advances work past its completed step.
    fn work_completion(
        &mut self,
        completed: CompletedWork,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        match completed {
            CompletedWork::Preparation(preparation, result) => {
                self.preparation_completion(preparation, result, effect_handler)
            }
            CompletedWork::Encoding(encoding, result) => {
                self.encoding_completion(encoding, result, effect_handler)
            }
            CompletedWork::Publication(completed) => {
                self.publication_completion(completed, effect_handler)
            }
        }
    }

    async fn with_auth_refresh<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                () = poll_fn(|cx| self.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)),
                    if self.auth.is_active() => {}
                result = &mut work => return result,
            }
        }
    }

    async fn wait_for_shutdown_auth(&mut self, deadline: tokio::time::Instant) {
        let wait = async {
            while !self.publisher.is_ready(self.auth.is_ready()) && self.auth.is_active() {
                poll_fn(|cx| self.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)).await;
            }
        };
        if tokio::time::timeout_at(deadline, wait).await.is_err() {
            otel_warn!(
                "geneva_metrics_exporter.shutdown.deadline_exceeded",
                message = "authentication refresh unavailable before the shutdown deadline"
            );
        }
    }

    /// Completes `work` before the shutdown `deadline`, or abandons it. Successful results that
    /// `needs_auth` to publish first wait for refreshed credentials, bounded by both deadlines.
    async fn finish_work<T>(
        &mut self,
        mut work: Box<InFlightWork<T>>,
        deadline: tokio::time::Instant,
        effect_handler: &EffectHandler<OtapPdata>,
        complete: fn(
            &mut Self,
            Box<InFlightWork<T>>,
            Result<T, PrepareError>,
            &EffectHandler<OtapPdata>,
        ) -> WorkState,
        needs_auth: fn(&T) -> bool,
    ) -> WorkState {
        if tokio::time::Instant::now() < deadline {
            let future = self.with_auth_refresh(work.future.as_mut());
            if let Ok(result) = tokio::time::timeout_at(deadline, future).await {
                // Credentials may expire while the work yields.
                if result.as_ref().is_ok_and(needs_auth) {
                    self.wait_for_shutdown_auth(deadline.min(work.deadline))
                        .await;
                }
                return complete(self, work, result, effect_handler);
            }
        }
        let nack = NackMsg::new(
            "Geneva metrics exporter shutdown deadline exhausted while preparing or encoding",
            work.data,
        );
        self.abandon_at_shutdown(work.attempt, nack, effect_handler)
    }

    async fn finish_shutdown_work(
        &mut self,
        mut work: WorkState,
        deadline: Instant,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        let deadline = tokio::time::Instant::from_std(deadline);
        loop {
            let mut publication = match work {
                WorkState::Idle => return Ok(()),
                WorkState::Notifying(completion) => {
                    match tokio::time::timeout_at(deadline, self.with_auth_refresh(completion))
                        .await
                    {
                        Ok(result) => result?,
                        Err(_) => {
                            otel_warn!(
                                "geneva_metrics_exporter.shutdown.deadline_exceeded",
                                message =
                                    "completion notification abandoned at the shutdown deadline"
                            );
                        }
                    }
                    return Ok(());
                }
                WorkState::Preparing(preparation) => {
                    work = self
                        .finish_work(
                            preparation,
                            deadline,
                            effect_handler,
                            Self::preparation_completion,
                            |prepared| !prepared.publications.is_empty(),
                        )
                        .await;
                    continue;
                }
                WorkState::Encoding(encoding) => {
                    work = self
                        .finish_work(
                            encoding,
                            deadline,
                            effect_handler,
                            Self::encoding_completion,
                            |_| true,
                        )
                        .await;
                    continue;
                }
                WorkState::Publishing(publication) => publication,
            };
            let publication_deadline = deadline.min(publication.deadline);
            // A started request is polled once past the deadline so a finished one keeps its
            // result; an unstarted one is never started.
            let result = if publication.started || tokio::time::Instant::now() < deadline {
                tokio::time::timeout_at(
                    publication_deadline,
                    self.with_auth_refresh(publication.request.as_mut()),
                )
                .await
                .ok()
            } else {
                None
            };
            let Some(result) = result else {
                let nack = NackMsg::new(
                    "Geneva metrics exporter shutdown deadline exhausted during publication",
                    publication.data,
                );
                work = self.abandon_at_shutdown(publication.attempt, nack, effect_handler);
                continue;
            };
            let completed = publication.complete(result, &mut self.metrics);
            if completed.result.is_ok() && !completed.remaining.as_slice().is_empty() {
                self.wait_for_shutdown_auth(publication_deadline).await;
            }
            work = self.publication_completion(completed, effect_handler);
        }
    }
}

#[async_trait(?Send)]
impl Exporter<OtapPdata> for GenevaMetricsExporter {
    async fn start(
        mut self: Box<Self>,
        mut msg_chan: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        let margin_sleep = tokio::time::sleep_until(tokio::time::Instant::now());
        tokio::pin!(margin_sleep);
        let mut armed_margin_deadline: Option<Instant> = None;
        let mut work = WorkState::Idle;
        let mut shutdown_drain_deadline: Option<Instant> = None;

        loop {
            if let Some(deadline) = shutdown_drain_deadline {
                self.finish_shutdown_work(std::mem::take(&mut work), deadline, &effect_handler)
                    .await?;
            }
            let accepting_pdata = self.publisher.is_ready(self.auth.is_ready())
                && matches!(work, WorkState::Idle)
                && shutdown_drain_deadline.is_none();
            let auth_margin_deadline = self
                .publisher
                .refresh_deadline(self.auth.refresh_deadline());
            if auth_margin_deadline != armed_margin_deadline {
                if let Some(deadline) = auth_margin_deadline {
                    margin_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(deadline));
                }
                armed_margin_deadline = auth_margin_deadline;
            }

            let msg = tokio::select! {
                biased;

                () = &mut margin_sleep, if auth_margin_deadline.is_some() => {
                    continue;
                }

                () = poll_fn(|cx| self.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)), if self.auth.is_active() => {
                    continue;
                }

                // Check the inbox before every poll of work, even right after a step completes.
                // Pdata is only admitted while idle or draining.
                msg = msg_chan.recv_when(accepting_pdata || shutdown_drain_deadline.is_some()) => msg?,

                result = work.wait(&mut self.metrics) => {
                    if let Some(completed) = result? {
                        work = self.work_completion(completed, &effect_handler);
                    }
                    continue;
                }
            };

            match msg {
                Message::Control(NodeControlMsg::Shutdown { deadline, .. }) => {
                    let work_deadline =
                        shutdown_drain_deadline.map_or(deadline, |local| local.min(deadline));
                    self.finish_shutdown_work(
                        std::mem::take(&mut work),
                        work_deadline,
                        &effect_handler,
                    )
                    .await?;
                    return Ok(TerminalState::new(
                        deadline,
                        self.metrics.terminal_snapshots(),
                    ));
                }
                Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                }) => {
                    if let Err(error) = self.metrics.report(&mut metrics_reporter) {
                        otel_warn!("geneva_metrics_exporter.telemetry.failed", error = %error);
                    }
                }
                Message::PData(mut data) => {
                    if !accepting_pdata {
                        // Closed admission only delivers pdata during shutdown.
                        // The inbox hides the pipeline deadline until draining
                        // completes, so share one local timeout across the drain.
                        let deadline =
                            *shutdown_drain_deadline.get_or_insert_with(|| match &work {
                                WorkState::Preparing(preparation) => {
                                    preparation.deadline.into_std()
                                }
                                WorkState::Encoding(encoding) => encoding.deadline.into_std(),
                                WorkState::Publishing(publication) => {
                                    publication.deadline.into_std()
                                }
                                WorkState::Idle | WorkState::Notifying(_) => {
                                    (tokio::time::Instant::now() + self.publisher.timeout())
                                        .into_std()
                                }
                            });
                        if !matches!(work, WorkState::Idle) {
                            self.finish_shutdown_work(
                                std::mem::take(&mut work),
                                deadline,
                                &effect_handler,
                            )
                            .await?;
                        }
                        if data.signal_type() == SignalType::Metrics {
                            self.wait_for_shutdown_auth(tokio::time::Instant::from_std(deadline))
                                .await;
                        }
                        if tokio::time::Instant::now() >= tokio::time::Instant::from_std(deadline) {
                            let mut attempt = self.metrics.attempt(data.signal_type());
                            attempt.set_item_count_with(|| data.num_items() as u64);
                            let nack = NackMsg::new(SHUTDOWN_AT_CAPACITY_MESSAGE, data);
                            work =
                                WorkState::Notifying(self.refuse(attempt, nack, &effect_handler));
                            continue;
                        }
                    }
                    work = self.start_publication(data, &effect_handler);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::publishing::test_support::{
        mapping_config, otap_pdata, otlp_pdata, oversized_request, single_point_request,
    };
    use super::*;
    use futures::StreamExt;
    use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
    use otel_arrow_dfe_channel::mpsc;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::capability::CapabilityError;
    use otel_arrow_dfe_engine::capability::auth::BearerToken;
    use otel_arrow_dfe_engine::capability::auth::bearer_token_provider::TokenStream;
    use otel_arrow_dfe_engine::clock::SimClock;
    use otel_arrow_dfe_engine::control::{
        PipelineCompletionMsg, PipelineCompletionMsgReceiver, pipeline_completion_msg_channel,
    };
    use otel_arrow_dfe_engine::local::message::LocalReceiver;
    use otel_arrow_dfe_engine::message::Receiver;
    use otel_arrow_dfe_engine::node::NodeId;
    use otel_arrow_dfe_otap::testing::TestCallData;
    use otel_arrow_dfe_telemetry::metrics::{MetricSetSnapshot, MetricValue};
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use std::cell::{Cell, RefCell};
    use std::pin::pin;
    use std::task::Poll;
    use std::time::{Duration, Instant};
    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    type ControlSender = mpsc::Sender<NodeControlMsg<OtapPdata>>;
    type Completions = PipelineCompletionMsgReceiver<OtapPdata>;

    struct TestTokenProvider {
        updates: RefCell<Option<UnboundedReceiver<BearerToken>>>,
        observations: UnboundedSender<()>,
    }

    struct TokenController {
        updates: UnboundedSender<BearerToken>,
        observations: UnboundedReceiver<()>,
    }

    impl TokenController {
        fn publish(&self, value: &str) {
            let token = BearerToken::without_expiry(value.to_string());
            self.updates
                .unbounded_send(token)
                .expect("test token stream should remain open");
        }

        async fn wait_until_observed(&mut self) {
            self.observations
                .next()
                .await
                .expect("exporter should observe the test token update");
        }
    }

    impl TestTokenProvider {
        fn new(initial_token: Option<&str>) -> (Self, TokenController) {
            let (updates_tx, updates_rx) = unbounded();
            let (observations_tx, observations_rx) = unbounded();
            let controller = TokenController {
                updates: updates_tx,
                observations: observations_rx,
            };
            if let Some(token) = initial_token {
                controller.publish(token);
            }
            (
                Self {
                    updates: RefCell::new(Some(updates_rx)),
                    observations: observations_tx,
                },
                controller,
            )
        }
    }

    #[async_trait(?Send)]
    impl LocalBearerTokenProvider for TestTokenProvider {
        async fn get_token(&self) -> Result<BearerToken, CapabilityError> {
            panic!("the shared HTTP auth adapter should consume the token stream")
        }

        fn token_stream(&self) -> TokenStream {
            let observations = self.observations.clone();
            let updates = self
                .updates
                .borrow_mut()
                .take()
                .expect("test token stream should be subscribed once")
                .inspect(move |_| {
                    observations
                        .unbounded_send(())
                        .expect("test token observer should remain open");
                });
            Box::pin(updates)
        }
    }

    fn subscribe(data: OtapPdata, call_id: usize) -> OtapPdata {
        data.test_subscribe_to(
            Interests::ACKS | Interests::NACKS,
            TestCallData::default().into(),
            call_id,
        )
    }

    fn metrics_pdata(call_id: usize) -> OtapPdata {
        subscribe(otlp_pdata(single_point_request()), call_id)
    }

    fn completion_harness() -> (EffectHandler<OtapPdata>, Completions) {
        completion_harness_with_capacity(4)
    }

    fn completion_harness_with_capacity(
        capacity: usize,
    ) -> (EffectHandler<OtapPdata>, Completions) {
        let (_, reporter) = MetricsReporter::create_new_and_receiver(10);
        let mut effect_handler = EffectHandler::new(
            NodeId {
                index: 0,
                name: "geneva-metrics-test".to_string().into(),
            },
            reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let (completion_tx, completion_rx) = pipeline_completion_msg_channel(capacity);
        effect_handler.set_pipeline_completion_msg_sender(completion_tx);
        (effect_handler, completion_rx)
    }

    /// A completion harness whose only slot is already full, so the next ACK
    /// or NACK blocks.
    async fn blocked_completion_harness() -> (EffectHandler<OtapPdata>, Completions) {
        let (effect_handler, completions) = completion_harness_with_capacity(1);
        effect_handler
            .notify_nack(NackMsg::new(
                "occupy the completion channel",
                metrics_pdata(0),
            ))
            .await
            .expect("completion channel should accept its first message");
        (effect_handler, completions)
    }

    async fn expect_ack(completions: &mut Completions) {
        match completions.recv().await.expect("completion should arrive") {
            PipelineCompletionMsg::DeliverAck { .. } => {}
            PipelineCompletionMsg::DeliverNack { nack } => {
                panic!("expected ACK, got NACK: {}", nack.reason)
            }
        }
    }

    async fn expect_nack(completions: &mut Completions) -> NackMsg<OtapPdata> {
        match completions.recv().await.expect("completion should arrive") {
            PipelineCompletionMsg::DeliverNack { nack } => nack,
            PipelineCompletionMsg::DeliverAck { .. } => panic!("expected NACK, got ACK"),
        }
    }

    /// Expects a retryable NACK for an input whose own deadline expired.
    async fn expect_deadline_nack(completions: &mut Completions) {
        let nack = expect_nack(completions).await;
        assert!(!nack.permanent, "deadline expiry should allow retry");
        assert_eq!(nack.reason, PublishError::DeadlineExceeded.to_string());
    }

    /// Expects a retryable NACK for work interrupted by the shutdown deadline.
    async fn expect_shutdown_nack(completions: &mut Completions) {
        let nack = expect_nack(completions).await;
        assert!(!nack.permanent, "shutdown expiry should allow retry");
        assert!(
            nack.reason
                .contains("shutdown deadline exhausted while preparing or encoding"),
            "unexpected NACK reason: {}",
            nack.reason
        );
    }

    /// Delivers the completion of work that finished without starting a request.
    async fn deliver_completion(work: WorkState, context: &str) {
        let WorkState::Notifying(completion) = work else {
            panic!("{context}");
        };
        completion.await.expect("completion should be delivered");
    }

    /// Runs preparation and encoding to completion, as the start loop does.
    async fn settle(
        exporter: &mut GenevaMetricsExporter,
        mut work: WorkState,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        while matches!(work, WorkState::Preparing(_) | WorkState::Encoding(_)) {
            let completed = work
                .wait(&mut exporter.metrics)
                .await
                .expect("preparation and encoding should not fail the exporter")
                .expect("preparation and encoding should complete with a result");
            work = exporter.work_completion(completed, effect_handler);
        }
        work
    }

    /// Starts publishing `data`, running preparation and encoding to completion.
    async fn start_settled_publication(
        exporter: &mut GenevaMetricsExporter,
        data: OtapPdata,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let work = exporter.start_publication(data, effect_handler);
        settle(exporter, work, effect_handler).await
    }

    /// Polls work once, as one start loop iteration does.
    async fn poll_once(
        exporter: &mut GenevaMetricsExporter,
        work: &mut WorkState,
    ) -> Poll<Option<CompletedWork>> {
        let wait = pin!(work.wait(&mut exporter.metrics));
        futures::poll!(wait).map(|result| result.expect("work should not fail the exporter"))
    }

    fn message_channel(
        capacity: usize,
    ) -> (
        ControlSender,
        mpsc::Sender<OtapPdata>,
        ExporterInbox<OtapPdata>,
    ) {
        let (control_tx, control_rx) = mpsc::Channel::new(capacity);
        let (pdata_tx, pdata_rx) = mpsc::Channel::new(capacity);
        (
            control_tx,
            pdata_tx,
            ExporterInbox::new(
                Receiver::Local(LocalReceiver::mpsc(control_rx)),
                Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
                0,
                Interests::empty(),
            ),
        )
    }

    async fn send_shutdown(control_tx: &ControlSender, deadline: Instant) {
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline,
                reason: "test shutdown".to_owned(),
            })
            .await
            .expect("shutdown should be queued");
    }

    async fn collect_telemetry(control_tx: &ControlSender) -> Vec<MetricSetSnapshot> {
        let (snapshots, reporter) = MetricsReporter::create_new_and_receiver(8);
        control_tx
            .send_async(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            })
            .await
            .expect("telemetry collection should be queued");
        let mut collected = Vec::new();
        for _ in 0..4 {
            collected.push(
                snapshots
                    .recv_async()
                    .await
                    .expect("shared snapshot should arrive"),
            );
        }
        collected
    }

    /// Runs the exporter alongside `driver`, failing unless both finish within
    /// `limit` and the exporter shuts down cleanly.
    async fn run_exporter<T>(
        exporter: GenevaMetricsExporter,
        msg_chan: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
        limit: Duration,
        driver: impl Future<Output = T>,
    ) -> (TerminalState, T) {
        let (result, output) = tokio::time::timeout(limit, async {
            tokio::join!(Box::new(exporter).start(msg_chan, effect_handler), driver)
        })
        .await
        .expect("exporter and test driver should finish within the limit");
        (result.expect("exporter should shut down cleanly"), output)
    }

    fn exporter_with_publisher(
        publisher: MetricsPublisher,
        token_provider: TestTokenProvider,
    ) -> GenevaMetricsExporter {
        GenevaMetricsExporter::new(
            mapping_config(),
            publisher,
            Box::new(token_provider),
            ExporterMetrics::register(
                &otel_arrow_dfe_engine::testing::test_pipeline_ctx_with_interests(
                    Interests::NODE_INPUT_METRICS
                        | Interests::NODE_LOCAL_DURATION
                        | Interests::NODE_ITEM_COUNTS
                        | Interests::NODE_SIZE,
                )
                .0,
            ),
        )
    }

    fn exporter(endpoint: &str, token_provider: TestTokenProvider) -> GenevaMetricsExporter {
        // Generous so loaded CI cannot time out local mock-server requests.
        let publisher = MetricsPublisher::new(
            endpoint,
            &mapping_config().monitoring_account,
            Duration::from_secs(10),
        )
        .expect("publisher should be created");
        exporter_with_publisher(publisher, token_provider)
    }

    /// Builds an exporter that has already consumed its initial bearer token.
    async fn ready_exporter(endpoint: &str) -> (GenevaMetricsExporter, TokenController) {
        let (provider, mut controller) = TestTokenProvider::new(Some("initial-token"));
        let mut exporter = exporter(endpoint, provider);
        poll_fn(|cx| exporter.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)).await;
        controller.wait_until_observed().await;
        (exporter, controller)
    }

    /// Builds an exporter that never touches the network. Each publication is
    /// reported on the returned stream before `request` supplies its outcome,
    /// so start-loop tests can run on paused Tokio time.
    fn scripted_exporter(
        timeout: Duration,
        token_provider: TestTokenProvider,
        request: impl Fn() -> LocalBoxFuture<'static, Result<(), PublishError>> + 'static,
    ) -> (GenevaMetricsExporter, UnboundedReceiver<()>) {
        let (started_tx, started_rx) = unbounded();
        let publisher = MetricsPublisher::scripted(timeout, move || {
            started_tx
                .unbounded_send(())
                .expect("test should observe every publication request");
            request()
        });
        (
            exporter_with_publisher(publisher, token_provider),
            started_rx,
        )
    }

    fn stalled_request() -> LocalBoxFuture<'static, Result<(), PublishError>> {
        Box::pin(std::future::pending())
    }

    /// Starts one input split into two packets, up to publishing the first.
    async fn start_two_packet_publication(
        exporter: &mut GenevaMetricsExporter,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let work = start_split_publication(exporter, effect_handler, metrics_pdata(1), 2).await;
        settle(exporter, work, effect_handler).await
    }

    /// Starts the first of `count` packets, each prepared from `data`.
    async fn start_split_publication(
        exporter: &mut GenevaMetricsExporter,
        effect_handler: &EffectHandler<OtapPdata>,
        data: OtapPdata,
        count: usize,
    ) -> WorkState {
        let mut packets = Vec::new();
        for _ in 0..count {
            packets.extend(
                prepare_publication(data.payload_ref(), &mapping_config())
                    .await
                    .expect("prepare packet")
                    .publications,
            );
        }
        assert_eq!(
            packets.len(),
            count,
            "each preparation should fit one packet"
        );
        exporter.start_next_publication(
            data,
            packets.into_iter(),
            tokio::time::Instant::now() + exporter.publisher.timeout(),
            effect_handler,
        )
    }

    fn metric_value<'a>(
        snapshots: &'a [MetricSetSnapshot],
        outcome: &str,
        name: &str,
    ) -> &'a MetricValue {
        snapshots
            .iter()
            .find_map(|snapshot| {
                if snapshot.descriptor().name != "exporter.attempted"
                    || snapshot.measurement_attribute_value("signal") != Some("metrics")
                    || snapshot.measurement_attribute_value("outcome") != Some(outcome)
                {
                    return None;
                }
                snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|field| field.name == name)
                    .map(|index| &snapshot.get_metrics()[index])
            })
            .expect("expected shared exporter metric")
    }

    fn assert_metric(snapshots: &[MetricSetSnapshot], outcome: &str, name: &str, expected: u64) {
        assert_eq!(
            metric_value(snapshots, outcome, name),
            &MetricValue::U64(expected),
            "{outcome} {name}"
        );
    }

    /// Mounts a POST response, optionally matching one bearer token, that must be hit `times` times.
    async fn mock_post(server: &MockServer, token: Option<&str>, status: u16, times: u64) {
        let mock = Mock::given(method("POST"));
        let mock = match token {
            Some(token) => mock.and(header("authorization", format!("Bearer {token}"))),
            None => mock,
        };
        mock.respond_with(ResponseTemplate::new(status))
            .expect(times)
            .mount(server)
            .await;
    }

    /// Scenario: Native OTAP metrics are queued before the bearer provider publishes its initial token.
    /// Guarantees: The start loop publishes and ACKs native metrics after auth arrives, then reports the standard exporter measurements.
    #[tokio::test]
    async fn start_loop_waits_for_initial_auth() {
        let server = MockServer::start().await;
        mock_post(&server, None, 200, 1).await;
        let (provider, mut controller) = TestTokenProvider::new(None);
        let exporter = exporter(&server.uri(), provider);
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);

        let driver = async {
            pdata_tx
                .send_async(subscribe(otap_pdata(single_point_request()), 1))
                .await
                .expect("pdata should be queued before auth is ready");
            controller.publish("fresh-token");
            controller.wait_until_observed().await;
            expect_ack(&mut completions).await;

            let collected = collect_telemetry(&control_tx).await;
            assert_metric(&collected, "success", "messages", 1);
            assert_metric(&collected, "success", "items", 1);
            assert!(!metric_value(&collected, "success", "payload.size").is_zero());
            assert!(!metric_value(&collected, "success", "duration").is_zero());

            send_shutdown(&control_tx, Instant::now()).await;
            drop(pdata_tx);
        };

        let (terminal_state, ()) = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(10),
            driver,
        )
        .await;
        assert!(
            terminal_state.is_empty(),
            "periodic reporting must clear deltas"
        );
    }

    /// Scenario: The source token expires before cached Geneva credentials, during normal operation or shutdown draining.
    /// Guarantees: New inputs and split packets publish and ACK without a source refresh or another exchange, including during shutdown.
    #[tokio::test]
    async fn cached_exchange_credentials_outlive_source_token() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use serde_json::json;
        use std::time::SystemTime;

        // Expire the source snapshot explicitly; real sockets do not use paused Tokio time.
        for shutting_down in [false, true] {
            let home = MockServer::start().await;
            let publication = MockServer::start().await;
            let exp = (SystemTime::now() + Duration::from_secs(3600))
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("expiry follows the Unix epoch")
                .as_secs();
            let token = format!(
                "e30.{}.signature",
                URL_SAFE_NO_PAD.encode(json!({"exp": exp}).to_string())
            );
            Mock::given(method("GET"))
                .and(header("authorization", "Bearer source-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "gigEndpoint": publication.uri(),
                    "gigAuthToken": token,
                })))
                .expect(1)
                .mount(&home)
                .await;
            mock_post(&publication, Some(&token), 200, 4).await;
            let publisher = MetricsPublisher::new_token_exchange(
                &home.uri(),
                &mapping_config().monitoring_account,
                Duration::from_secs(10),
            )
            .expect("valid exchange publisher");
            let (provider, mut controller) = TestTokenProvider::new(Some("source-token"));
            let mut exporter = exporter_with_publisher(publisher, provider);
            poll_fn(|cx| exporter.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)).await;
            controller.wait_until_observed().await;
            let (effect_handler, mut completions) = completion_harness();
            let work = exporter.start_publication(metrics_pdata(0), &effect_handler);
            exporter
                .finish_shutdown_work(
                    work,
                    Instant::now() + Duration::from_secs(10),
                    &effect_handler,
                )
                .await
                .expect("initial publication should succeed");
            expect_ack(&mut completions).await;

            controller
                .updates
                .unbounded_send(BearerToken::with_expiry(
                    "source-token".to_owned(),
                    Some(Instant::now()),
                ))
                .expect("publish expired source snapshot");
            poll_fn(|cx| exporter.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)).await;
            controller.wait_until_observed().await;
            assert!(!exporter.auth.is_ready());
            assert!(exporter.publisher.is_ready(false));

            let mut work = start_two_packet_publication(&mut exporter, &effect_handler).await;
            if shutting_down {
                exporter
                    .finish_shutdown_work(
                        work,
                        Instant::now() + Duration::from_secs(10),
                        &effect_handler,
                    )
                    .await
                    .expect("shutdown should use cached credentials for both packets");
            } else {
                while !matches!(work, WorkState::Idle) {
                    if let Some(completed) = work
                        .wait(&mut exporter.metrics)
                        .await
                        .expect("publication should complete")
                    {
                        work = exporter.work_completion(completed, &effect_handler);
                    }
                }
            }
            expect_ack(&mut completions).await;

            let (control_tx, pdata_tx, msg_chan) = message_channel(4);
            pdata_tx
                .send_async(metrics_pdata(2))
                .await
                .expect("queue metrics without ready source auth");
            if shutting_down {
                send_shutdown(&control_tx, Instant::now() + Duration::from_secs(10)).await;
                drop(pdata_tx);
            }
            let driver = async {
                expect_ack(&mut completions).await;
                if !shutting_down {
                    send_shutdown(&control_tx, Instant::now()).await;
                }
            };
            let (terminal, ()) = run_exporter(
                exporter,
                msg_chan,
                effect_handler,
                Duration::from_secs(30),
                driver,
            )
            .await;
            assert_metric(terminal.metrics(), "success", "messages", 4);
            home.verify().await;
            publication.verify().await;
        }
    }

    /// Scenario: Cached Geneva credentials expire while the idle exporter waits for input without a source token.
    /// Guarantees: Cache expiry closes admission without NACKing the next input, and a source-token refresh releases that same input for publication and ACK.
    #[tokio::test(start_paused = true)]
    async fn cache_expiry_closes_idle_admission_until_source_refresh() {
        use futures::poll;

        let (provider, mut controller) = TestTokenProvider::new(None);
        let usable_until = Instant::now() + Duration::from_secs(60);
        let (started_tx, mut started_rx) = unbounded();
        let (publisher, expire_cache) = MetricsPublisher::scripted_with_cached_credentials(
            Duration::from_secs(10),
            usable_until,
            move || {
                started_tx.unbounded_send(()).expect("observe publication");
                Box::pin(async { Ok(()) })
            },
        );
        assert_eq!(publisher.refresh_deadline(None), Some(usable_until));
        let exporter = exporter_with_publisher(publisher, provider);
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(1);
        let mut running = Box::pin(Box::new(exporter).start(msg_chan, effect_handler));

        // Poll until the idle receive and cache timer are armed. Tokio's paused
        // clock does not expire std::time credentials, so expire both explicitly.
        assert!(poll!(&mut running).is_pending());
        expire_cache();
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(poll!(&mut running).is_pending());
        pdata_tx
            .send_async(metrics_pdata(1))
            .await
            .expect("queue metrics after cache expiry");
        assert!(poll!(&mut running).is_pending());
        assert!(poll!(started_rx.next()).is_pending());
        assert!(
            poll!(std::pin::pin!(completions.recv())).is_pending(),
            "expired cache must backpressure, not NACK, the input"
        );

        let driver = async {
            controller.publish("fresh-source-token");
            controller.wait_until_observed().await;
            started_rx
                .next()
                .await
                .expect("queued input should publish after source refresh");
            expect_ack(&mut completions).await;
            send_shutdown(&control_tx, tokio::time::Instant::now().into_std()).await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(running, driver)
        })
        .await
        .expect("exporter and refresh should complete within the deadline");
        let terminal = result.expect("exporter should shut down cleanly");
        assert_metric(terminal.metrics(), "success", "messages", 1);
    }

    /// Scenario: Shutdown is already queued with two healthy publications buffered.
    /// Guarantees: Occupied capacity waits within the grace period, both inputs are ACKed, and both attempts reach terminal telemetry.
    #[tokio::test]
    async fn shutdown_publishes_healthy_buffered_metrics() {
        let server = MockServer::start().await;
        mock_post(&server, None, 200, 2).await;
        let (provider, _controller) = TestTokenProvider::new(Some("ready-token"));
        let exporter = exporter(&server.uri(), provider);
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);
        for call_id in 1..=2 {
            pdata_tx
                .send_async(metrics_pdata(call_id))
                .await
                .expect("buffer metrics");
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        send_shutdown(&control_tx, deadline).await;
        drop(pdata_tx);
        let driver = async {
            for _ in 0..2 {
                expect_ack(&mut completions).await;
            }
        };

        let (terminal, ()) = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(10),
            driver,
        )
        .await;
        assert_eq!(terminal.deadline(), deadline);
        assert_metric(terminal.metrics(), "success", "messages", 2);
        assert_metric(terminal.metrics(), "success", "items", 2);
    }

    /// Scenario: A split input starts during shutdown draining while upstream remains open.
    /// Guarantees: The input deadline cancels the active packet and prevents later packets without waiting for another inbox message.
    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_split_publication_while_upstream_remains_open() {
        assert_shutdown_bounds_split_publication(true, true, Duration::from_secs(60)).await;
    }

    /// Scenario: A split input is the first buffered input drained with ready auth and an engine clock ahead of paused Tokio time, with upstream open or closed and either a short or long shutdown grace period.
    /// Guarantees: The first input shares one publication budget, honors an earlier delivered shutdown deadline (including channel closure), is retryably NACKed on expiry, and starts no further packets.
    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_first_buffered_split_publication() {
        for upstream_open in [true, false] {
            for grace_period in [Duration::from_secs(6), Duration::from_secs(60)] {
                assert_shutdown_bounds_split_publication(false, upstream_open, grace_period).await;
            }
        }
    }

    async fn assert_shutdown_bounds_split_publication(
        preliminary_input: bool,
        upstream_open: bool,
        grace_period: Duration,
    ) {
        let clock = SimClock::new();
        let _clock_guard = clock.install();
        let tokio_now = tokio::time::Instant::now();
        // Model setup outlasting the grace period while Tokio time is paused.
        clock.advance_to(tokio_now.into_std() + grace_period + Duration::from_secs(1));
        // Preserve Tokio's timer alignment even if the system clock is further ahead.
        let alignment = clock.now().duration_since(tokio_now.into_std());
        tokio::time::advance(Duration::from_secs(alignment.as_secs() + 1)).await;
        clock.advance_to(tokio::time::Instant::now().into_std());

        let split_data = subscribe(otlp_pdata(oversized_request()), 2);
        let publisher_timeout = Duration::from_secs(10);
        let (provider, _controller) = TestTokenProvider::new(Some("ready-token"));
        let calls = Cell::new(0_u32);
        let (exporter, mut requests) = scripted_exporter(publisher_timeout, provider, move || {
            let delay = if calls.replace(calls.get() + 1) == 0 {
                Duration::from_secs(4)
            } else {
                Duration::from_secs(8)
            };
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(())
            })
        });
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);
        if preliminary_input {
            pdata_tx
                .send_async(metrics_pdata(1))
                .await
                .expect("first input should be buffered");
        }
        pdata_tx
            .send_async(split_data)
            .await
            .expect("split input should be buffered");
        let deadline = (tokio::time::Instant::now() + grace_period).into_std();
        send_shutdown(&control_tx, deadline).await;
        let pdata_tx = upstream_open.then_some(pdata_tx);

        let driver = async {
            requests
                .next()
                .await
                .expect("the first input should start a publication");
            let first_started_at = tokio::time::Instant::now();
            if upstream_open {
                requests
                    .next()
                    .await
                    .expect("a second publication should start");
                if preliminary_input {
                    expect_ack(&mut completions).await;
                }
            }
            let nack = expect_nack(&mut completions).await;
            assert!(!nack.permanent, "deadline expiry should allow retry");
            let budget_deadline = first_started_at + publisher_timeout.min(grace_period);
            if upstream_open {
                assert_eq!(
                    tokio::time::Instant::now(),
                    budget_deadline,
                    "the split packet should be cancelled at the shared input or delivered shutdown deadline"
                );
            } else {
                assert!(
                    tokio::time::Instant::now() <= budget_deadline,
                    "channel closure may deliver an earlier shutdown, but must not extend publication"
                );
            }
            drop(pdata_tx);
        };

        let (terminal, ()) = {
            let work = run_exporter(
                exporter,
                msg_chan,
                effect_handler,
                Duration::from_secs(600),
                driver,
            );
            tokio::pin!(work);
            // Mirror the production inbox timer so paused Tokio time wakes the
            // independent engine clock at the pipeline deadline, not at the
            // next HTTP timer.
            let pipeline_timer = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
            tokio::pin!(pipeline_timer);
            poll_fn(|cx| {
                let _ = pipeline_timer.as_mut().poll(cx);
                clock.advance_to(tokio::time::Instant::now().into_std());
                work.as_mut().poll(cx)
            })
            .await
        };
        if upstream_open {
            assert_eq!(terminal.deadline(), deadline);
            assert_metric(terminal.metrics(), "success", "messages", 1);
        } else {
            assert!(
                terminal.deadline() <= deadline,
                "the exporter must honor the earlier shutdown delivered for channel closure"
            );
        }
        assert_metric(terminal.metrics(), "failure", "messages", 1);
        assert!(
            requests.next().await.is_none(),
            "no later packet of the split input may start"
        );
    }

    /// Scenario: A normal input splits into two packets whose individual delays fit the timeout but whose combined duration may exceed it.
    /// Guarantees: Both packets share one deadline, expiry produces exactly one retryable NACK, and the next input receives a fresh budget.
    #[tokio::test(start_paused = true)]
    async fn split_publications_share_input_timeout_during_normal_operation() {
        for second_delay in [Duration::from_secs(5), Duration::from_secs(8)] {
            let timeout = Duration::from_secs(10);
            let (provider, _controller) = TestTokenProvider::new(Some("ready-token"));
            let calls = Cell::new(0);
            let (exporter, mut requests) = scripted_exporter(timeout, provider, move || {
                let delay = match calls.replace(calls.get() + 1) {
                    0 => Duration::from_secs(4),
                    1 => second_delay,
                    _ => Duration::ZERO,
                };
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    Ok(())
                })
            });
            let split_data = subscribe(otlp_pdata(oversized_request()), 1);
            let (effect_handler, mut completions) = completion_harness();
            let (control_tx, pdata_tx, msg_chan) = message_channel(4);
            pdata_tx
                .send_async(split_data)
                .await
                .expect("split input should be buffered");

            let expires = Duration::from_secs(4) + second_delay > timeout;
            let driver = async {
                requests.next().await.expect("first packet should start");
                let started_at = tokio::time::Instant::now();
                requests.next().await.expect("second packet should start");
                if expires {
                    let nack = expect_nack(&mut completions).await;
                    assert!(!nack.permanent);
                    assert!(nack.reason.contains("input publication deadline exhausted"));
                } else {
                    expect_ack(&mut completions).await;
                }
                assert_eq!(
                    started_at.elapsed(),
                    timeout.min(Duration::from_secs(4) + second_delay),
                );
                pdata_tx
                    .send_async(metrics_pdata(2))
                    .await
                    .expect("next input should be accepted");
                requests.next().await.expect("next input should publish");
                expect_ack(&mut completions).await;
                send_shutdown(&control_tx, Instant::now()).await;
                drop(pdata_tx);
            };
            _ = run_exporter(
                exporter,
                msg_chan,
                effect_handler,
                Duration::from_secs(60),
                driver,
            )
            .await;
            assert!(
                requests.next().await.is_none(),
                "each input must resolve before accepting the next input",
            );
            assert!(
                completions.try_recv().is_err(),
                "each input must receive exactly one completion",
            );
        }
    }

    /// A 10,000-point gauge input, larger than one cooperative quantum.
    fn large_input() -> OtapPdata {
        use super::super::publishing::test_support::{gauge_point, gauge_request};

        let request = gauge_request(vec![gauge_point(Vec::new(), 0); 10_000]);
        subscribe(otlp_pdata(request), 1)
    }

    /// Sends a large input, then an empty one, so it returns once the exporter
    /// has taken the large input.
    async fn send_large_input(pdata_tx: &mpsc::Sender<OtapPdata>) {
        use super::super::publishing::test_support::gauge_request;

        pdata_tx
            .send_async(large_input())
            .await
            .expect("large input should be queued");
        pdata_tx
            .send_async(subscribe(otlp_pdata(gauge_request(Vec::new())), 2))
            .await
            .expect("the exporter should take the large input");
    }

    /// Scenario: An already-expired shutdown arrives while a large input is being prepared.
    /// Guarantees: The input is retryably NACKed and nothing is published.
    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_input_preparation() {
        let (provider, _controller) = TestTokenProvider::new(Some("ready-token"));
        let (exporter, mut requests) =
            scripted_exporter(Duration::from_secs(10), provider, stalled_request);
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(1);

        let driver = async {
            send_large_input(&pdata_tx).await;
            // Paused time freezes the engine clock, so expire against tokio's clock.
            send_shutdown(&control_tx, tokio::time::Instant::now().into_std()).await;
            expect_shutdown_nack(&mut completions).await;
        };
        let (terminal, ()) = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(60),
            driver,
        )
        .await;
        assert_metric(terminal.metrics(), "failure", "messages", 1);
        assert!(
            requests.next().await.is_none(),
            "an interrupted preparation must not publish"
        );
    }

    /// Scenario: The input timeout elapses while a large input is being prepared.
    /// Guarantees: The input is retryably NACKed with the input deadline reason, and nothing is published.
    #[tokio::test(start_paused = true)]
    async fn input_timeout_bounds_preparation() {
        let timeout = Duration::from_secs(10);
        let (provider, _controller) = TestTokenProvider::new(Some("ready-token"));
        let (exporter, mut requests) = scripted_exporter(timeout, provider, stalled_request);
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(1);

        let driver = async {
            send_large_input(&pdata_tx).await;
            tokio::time::advance(timeout).await;
            expect_deadline_nack(&mut completions).await;
            expect_ack(&mut completions).await;
            send_shutdown(&control_tx, Instant::now()).await;
        };
        let (terminal, ()) = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(60),
            driver,
        )
        .await;
        assert_metric(terminal.metrics(), "failure", "messages", 1);
        assert!(
            requests.next().await.is_none(),
            "an expired preparation must not publish"
        );
    }

    /// A scripted exporter whose initial token is already consumed.
    async fn ready_scripted_exporter(
        timeout: Duration,
        request: impl Fn() -> LocalBoxFuture<'static, Result<(), PublishError>> + 'static,
    ) -> (
        GenevaMetricsExporter,
        UnboundedReceiver<()>,
        TokenController,
    ) {
        let (provider, mut controller) = TestTokenProvider::new(Some("ready-token"));
        let (mut exporter, requests) = scripted_exporter(timeout, provider, request);
        poll_fn(|cx| exporter.auth.poll_refresh(cx, &GENEVA_METRICS_AUTH_EVENTS)).await;
        controller.wait_until_observed().await;
        (exporter, requests, controller)
    }

    /// Starts preparing a large input and checks that it yields before completing.
    async fn start_large_preparation(
        exporter: &mut GenevaMetricsExporter,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let mut work = exporter.start_publication(large_input(), effect_handler);
        assert!(
            poll_once(exporter, &mut work).await.is_pending(),
            "a large input should prepare cooperatively"
        );
        work
    }

    /// Starts encoding a large packet and checks that it yields before completing.
    async fn start_large_encoding(
        exporter: &mut GenevaMetricsExporter,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> WorkState {
        let mut work = start_split_publication(exporter, effect_handler, large_input(), 1).await;
        assert!(
            matches!(work, WorkState::Encoding(_)),
            "a packet should start encoding with usable auth"
        );
        assert!(
            poll_once(exporter, &mut work).await.is_pending(),
            "a large packet should encode cooperatively"
        );
        work
    }

    /// Makes the current source token unusable until auth refreshes.
    fn invalidate_auth(exporter: &mut GenevaMetricsExporter) {
        let (_, _, generation) = exporter.auth.header().expect("source token generation");
        exporter.auth.invalidate(generation);
    }

    /// Scenario: A small input starts publishing, as the start loop does when it receives pdata.
    /// Guarantees: Starting neither prepares nor encodes, leaving each first poll to the start
    /// loop, and small preparation and encoding each complete on that poll.
    #[tokio::test]
    async fn start_leaves_first_poll_to_start_loop() {
        let (mut exporter, _controller) = ready_exporter("http://127.0.0.1:1").await;
        let (effect_handler, _completions) = completion_harness();

        let mut work = exporter.start_publication(metrics_pdata(1), &effect_handler);
        assert!(
            matches!(work, WorkState::Preparing(_)),
            "starting must not prepare the input"
        );
        let Poll::Ready(Some(completed)) = poll_once(&mut exporter, &mut work).await else {
            panic!("a small input should prepare on its first poll");
        };
        let mut work = exporter.work_completion(completed, &effect_handler);
        assert!(
            matches!(work, WorkState::Encoding(_)),
            "starting a packet must not encode it"
        );
        let Poll::Ready(Some(completed)) = poll_once(&mut exporter, &mut work).await else {
            panic!("a small packet should encode on its first poll");
        };
        assert!(matches!(
            exporter.work_completion(completed, &effect_handler),
            WorkState::Publishing(_)
        ));
    }

    /// Scenario: An expired shutdown arrives as a packet finishes publishing, for a one-packet
    /// and a two-packet input.
    /// Guarantees: The finished packet's result is kept: a one-packet input is ACKed, and a
    /// split input is retryably NACKed before its next packet starts.
    #[tokio::test(start_paused = true)]
    async fn expired_shutdown_keeps_finished_publication() {
        for split in [false, true] {
            let (provider, _controller) = TestTokenProvider::new(Some("ready-token"));
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let release_rx = Cell::new(Some(release_rx));
            let (exporter, mut requests) = scripted_exporter(
                Duration::from_secs(10),
                provider,
                move || match release_rx.take() {
                    Some(release) => Box::pin(async move {
                        release.await.expect("test should release the first packet");
                        Ok(())
                    }),
                    None => stalled_request(),
                },
            );
            let (effect_handler, mut completions) = completion_harness();
            let (control_tx, pdata_tx, msg_chan) = message_channel(1);
            let request = if split {
                oversized_request()
            } else {
                single_point_request()
            };

            let driver = async {
                pdata_tx
                    .send_async(subscribe(otlp_pdata(request), 1))
                    .await
                    .expect("input should be queued");
                requests
                    .next()
                    .await
                    .expect("first packet should start publishing");
                // Neither call yields, so the exporter sees both on the same poll. Paused
                // time freezes the engine clock, so expire against tokio's clock.
                send_shutdown(&control_tx, tokio::time::Instant::now().into_std()).await;
                release_tx
                    .send(())
                    .expect("first packet should still be publishing");
                if split {
                    let nack = expect_nack(&mut completions).await;
                    assert!(!nack.permanent, "shutdown expiry should allow retry");
                    assert!(
                        nack.reason
                            .contains("shutdown deadline exhausted while preparing or encoding"),
                        "shutdown must stop the split input before its next packet: {}",
                        nack.reason
                    );
                } else {
                    expect_ack(&mut completions).await;
                }
            };
            let (terminal, ()) = run_exporter(
                exporter,
                msg_chan,
                effect_handler,
                Duration::from_secs(60),
                driver,
            )
            .await;
            assert_metric(
                terminal.metrics(),
                if split { "failure" } else { "success" },
                "messages",
                1,
            );
            assert!(
                requests.next().await.is_none(),
                "no packet may start after shutdown arrives"
            );
        }
    }

    /// Scenario: An already-expired shutdown finds a publication the start loop has not polled.
    /// Guarantees: The request never starts, and the input is retryably NACKed.
    #[tokio::test(start_paused = true)]
    async fn expired_shutdown_never_starts_publication() {
        let (mut exporter, _controller) = ready_exporter("http://127.0.0.1:1").await;
        let (effect_handler, mut completions) = completion_harness();
        let WorkState::Publishing(mut publication) =
            start_settled_publication(&mut exporter, metrics_pdata(1), &effect_handler).await
        else {
            panic!("publication should start");
        };
        let polled = Rc::new(Cell::new(false));
        let request_polled = Rc::clone(&polled);
        publication.request = Box::pin(async move {
            request_polled.set(true);
            Ok(())
        });
        // Paused time freezes the engine clock, so expire against tokio's clock.
        exporter
            .finish_shutdown_work(
                WorkState::Publishing(publication),
                tokio::time::Instant::now().into_std(),
                &effect_handler,
            )
            .await
            .expect("shutdown should finish");

        let nack = expect_nack(&mut completions).await;
        assert!(!nack.permanent, "shutdown expiry should allow retry");
        assert!(
            nack.reason.contains("during publication"),
            "unexpected NACK reason: {}",
            nack.reason
        );
        assert!(
            !polled.get(),
            "an expired shutdown must not start a request"
        );
    }

    /// Scenario: An already-expired shutdown arrives while a large packet is being encoded.
    /// Guarantees: The input is retryably NACKed and nothing is published.
    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_packet_encoding() {
        let (mut exporter, mut requests, _controller) =
            ready_scripted_exporter(Duration::from_secs(10), stalled_request).await;
        let (effect_handler, mut completions) = completion_harness();

        let work = start_large_encoding(&mut exporter, &effect_handler).await;
        // Paused time freezes the engine clock, so expire against tokio's clock.
        exporter
            .finish_shutdown_work(
                work,
                tokio::time::Instant::now().into_std(),
                &effect_handler,
            )
            .await
            .expect("shutdown should finish");

        expect_shutdown_nack(&mut completions).await;
        drop(exporter);
        assert!(
            requests.next().await.is_none(),
            "an interrupted encoding must not publish"
        );
    }

    /// Scenario: The input timeout elapses while a large packet is being encoded.
    /// Guarantees: The input is retryably NACKed with the input deadline reason, and nothing is published.
    #[tokio::test(start_paused = true)]
    async fn input_timeout_bounds_packet_encoding() {
        let timeout = Duration::from_secs(10);
        let (mut exporter, mut requests, _controller) =
            ready_scripted_exporter(timeout, stalled_request).await;
        let (effect_handler, mut completions) = completion_harness();

        let mut work = start_large_encoding(&mut exporter, &effect_handler).await;
        tokio::time::advance(timeout).await;
        let completed = work
            .wait(&mut exporter.metrics)
            .await
            .expect("encoding should not fail the exporter");
        let Some(CompletedWork::Encoding(encoding, result)) = completed else {
            panic!("encoding should complete");
        };
        assert!(matches!(result, Err(PrepareError::DeadlineExceeded)));
        deliver_completion(
            exporter.encoding_completion(encoding, result, &effect_handler),
            "an expired encoding should be NACKed",
        )
        .await;

        expect_deadline_nack(&mut completions).await;
        drop(exporter);
        assert!(
            requests.next().await.is_none(),
            "an expired encoding must not publish"
        );
    }

    /// Scenario: The input deadline has already elapsed when its next packet would start.
    /// Guarantees: The input is retryably NACKed and counted as a failure, like expiry while preparing, encoding, or publishing.
    #[tokio::test(start_paused = true)]
    async fn expired_deadline_between_packets_counts_as_failure() {
        // A zero timeout expires the input deadline before its first packet starts.
        let (mut exporter, _requests, _controller) =
            ready_scripted_exporter(Duration::ZERO, stalled_request).await;
        let (effect_handler, mut completions) = completion_harness();

        deliver_completion(
            start_split_publication(&mut exporter, &effect_handler, metrics_pdata(1), 1).await,
            "an expired input must not start a packet",
        )
        .await;

        expect_deadline_nack(&mut completions).await;
        let snapshots = exporter.metrics.terminal_snapshots();
        assert_metric(&snapshots, "failure", "messages", 1);
    }

    /// Scenario: Auth becomes unusable while shutdown finishes preparing or encoding, and refreshes only after that work completes.
    /// Guarantees: Shutdown waits for the refresh, then publishes and ACKs instead of NACKing.
    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_auth_lost_while_preparing_or_encoding() {
        for preparing in [true, false] {
            let (mut exporter, mut requests, controller) =
                ready_scripted_exporter(Duration::from_secs(10), || Box::pin(async { Ok(()) }))
                    .await;
            let (effect_handler, mut completions) = completion_harness();
            let work = if preparing {
                start_large_preparation(&mut exporter, &effect_handler).await
            } else {
                start_large_encoding(&mut exporter, &effect_handler).await
            };
            invalidate_auth(&mut exporter);
            assert!(!exporter.auth.is_ready());

            // The work never sleeps, so the refresh fires only after it completes.
            let refresh = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                controller.publish("fresh-token");
            };
            let deadline = (tokio::time::Instant::now() + Duration::from_secs(30)).into_std();
            let (result, ()) = tokio::join!(
                exporter.finish_shutdown_work(work, deadline, &effect_handler),
                refresh,
            );
            result.expect("shutdown should finish");

            expect_ack(&mut completions).await;
            assert!(
                requests.next().await.is_some(),
                "the packet should publish with refreshed credentials"
            );
        }
    }

    /// Scenario: Auth becomes unusable and never refreshes while shutdown finishes preparing or
    /// encoding, and the input deadline expires before the shutdown deadline.
    /// Guarantees: The input is retryably NACKed and counted as a deadline failure, not an auth
    /// refusal, and nothing is published.
    #[tokio::test(start_paused = true)]
    async fn shutdown_fails_input_expired_while_waiting_for_auth() {
        for preparing in [true, false] {
            let (mut exporter, mut requests, _controller) =
                ready_scripted_exporter(Duration::from_secs(10), stalled_request).await;
            let (effect_handler, mut completions) = completion_harness();
            let work = if preparing {
                start_large_preparation(&mut exporter, &effect_handler).await
            } else {
                start_large_encoding(&mut exporter, &effect_handler).await
            };
            invalidate_auth(&mut exporter);

            let deadline = (tokio::time::Instant::now() + Duration::from_secs(30)).into_std();
            exporter
                .finish_shutdown_work(work, deadline, &effect_handler)
                .await
                .expect("shutdown should finish");

            expect_deadline_nack(&mut completions).await;
            let snapshots = exporter.metrics.terminal_snapshots();
            assert_metric(&snapshots, "failure", "messages", 1);
            drop(exporter);
            assert!(
                requests.next().await.is_none(),
                "an expired input must not publish"
            );
        }
    }

    /// Scenario: Auth becomes unusable and never refreshes while shutdown finishes preparing a
    /// large input whose points are all rejected, leaving nothing to publish.
    /// Guarantees: Shutdown ACKs the no-op input without waiting on credentials it does not need,
    /// so it consumes none of the drain window.
    #[tokio::test(start_paused = true)]
    async fn shutdown_acks_empty_preparation_without_waiting_for_auth() {
        use super::super::publishing::test_support::{gauge_point, gauge_request};

        let (mut exporter, _requests, _controller) =
            ready_scripted_exporter(Duration::from_secs(10), stalled_request).await;
        let (effect_handler, mut completions) = completion_harness();
        // Flag 1 is NO_RECORDED_VALUE, so mapping rejects every point.
        let input = subscribe(
            otlp_pdata(gauge_request(vec![gauge_point(Vec::new(), 1); 10_000])),
            1,
        );
        let mut work = exporter.start_publication(input, &effect_handler);
        assert!(
            poll_once(&mut exporter, &mut work).await.is_pending(),
            "a large input should prepare cooperatively"
        );
        invalidate_auth(&mut exporter);

        let started = tokio::time::Instant::now();
        let deadline = (started + Duration::from_secs(30)).into_std();
        exporter
            .finish_shutdown_work(work, deadline, &effect_handler)
            .await
            .expect("shutdown should finish");

        assert_eq!(
            tokio::time::Instant::now(),
            started,
            "a no-op input must not wait for auth"
        );
        expect_ack(&mut completions).await;
    }

    /// Scenario: Auth is unusable before a large packet is encoded.
    /// Guarantees: The input is retryably NACKed before encoding, and nothing is published.
    #[tokio::test(start_paused = true)]
    async fn unusable_auth_refuses_packet_before_encoding() {
        let (provider, _controller) = TestTokenProvider::new(None);
        let (mut exporter, mut requests) =
            scripted_exporter(Duration::from_secs(10), provider, stalled_request);
        let (effect_handler, mut completions) = completion_harness();

        deliver_completion(
            start_split_publication(&mut exporter, &effect_handler, large_input(), 1).await,
            "unusable auth should refuse the packet before encoding",
        )
        .await;

        let nack = expect_nack(&mut completions).await;
        assert!(!nack.permanent, "missing auth should allow retry");
        assert!(nack.reason.contains("bearer token unavailable"));
        drop(exporter);
        assert!(
            requests.next().await.is_none(),
            "a refused packet must not publish"
        );
    }

    /// Scenario: Cached authentication becomes unusable and a replacement arrives during or between shutdown publications.
    /// Guarantees: Shutdown consumes refreshes while awaiting HTTP, waits for credentials between packets, and ACKs the entire input after both packets succeed.
    #[tokio::test]
    async fn shutdown_refreshes_auth_while_draining_split_publications() {
        for refresh_during_request in [true, false] {
            let server = MockServer::start().await;
            for token in ["initial-token", "fresh-token"] {
                mock_post(&server, Some(token), 200, 1).await;
            }
            let (mut exporter, mut controller) = ready_exporter(&server.uri()).await;
            let (effect_handler, mut completions) = completion_harness();
            let WorkState::Publishing(mut publication) =
                start_two_packet_publication(&mut exporter, &effect_handler).await
            else {
                panic!("first publication should start with usable authentication");
            };
            exporter.auth.invalidate(
                publication
                    .auth_generation
                    .expect("source token generation"),
            );
            assert!(!exporter.auth.is_ready());
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
            let original_request = publication.request;
            publication.request = Box::pin(async move {
                started_tx.send(()).expect("observe publication start");
                release_rx.await.expect("release first publication");
                let result = original_request.await;
                finished_tx
                    .send(())
                    .expect("observe publication completion");
                result
            });
            let driver = async {
                started_rx
                    .await
                    .expect("shutdown should poll the first publication");
                if refresh_during_request {
                    controller.publish("fresh-token");
                    controller.wait_until_observed().await;
                    release_tx
                        .send(())
                        .expect("release publication after refresh");
                    finished_rx.await.expect("first publication should finish");
                } else {
                    release_tx
                        .send(())
                        .expect("complete publication before refresh");
                    finished_rx.await.expect("first publication should finish");
                    controller.publish("fresh-token");
                    controller.wait_until_observed().await;
                }
            };
            let deadline = Instant::now() + Duration::from_secs(30);
            let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(
                    exporter.finish_shutdown_work(
                        WorkState::Publishing(publication),
                        deadline,
                        &effect_handler
                    ),
                    driver,
                )
            })
            .await
            .expect("shutdown should consume refreshed authentication and drain both packets");
            result.expect("shutdown publication work should succeed");
            expect_ack(&mut completions).await;
            let snapshots = exporter.metrics.terminal_snapshots();
            assert_metric(&snapshots, "success", "messages", 2);
        }
    }

    /// Scenario: An in-flight publication is cancelled at an expired or subsequently reached shutdown deadline.
    /// Guarantees: Cancellation sends a retryable NACK when completion delivery is ready without extending the deadline.
    #[tokio::test(start_paused = true)]
    async fn shutdown_nacks_cancelled_publication() {
        for remaining in [Duration::ZERO, Duration::from_secs(1)] {
            let (mut exporter, _controller) = ready_exporter("http://127.0.0.1:1").await;
            let (effect_handler, mut completions) = completion_harness();
            let WorkState::Publishing(mut publication) =
                start_settled_publication(&mut exporter, metrics_pdata(1), &effect_handler).await
            else {
                panic!("publication should start");
            };
            publication.request = stalled_request();
            publication.started = true;
            let deadline = tokio::time::Instant::now() + remaining;
            tokio::time::timeout(
                Duration::from_secs(10),
                exporter.finish_shutdown_work(
                    WorkState::Publishing(publication),
                    deadline.into_std(),
                    &effect_handler,
                ),
            )
            .await
            .expect("shutdown must remain bounded")
            .expect("shutdown should finish");
            assert_eq!(tokio::time::Instant::now(), deadline);
            let nack = tokio::time::timeout(Duration::from_secs(1), expect_nack(&mut completions))
                .await
                .expect("cancelled input should complete");
            assert!(!nack.permanent);
            assert!(nack.reason.contains("shutdown deadline exhausted"));
        }
    }

    /// Scenario: A split publication needs refreshed authentication, but no replacement arrives before shutdown expires.
    /// Guarantees: Waiting respects the original virtual deadline, never submits the next packet, and retryably NACKs the input.
    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_wait_for_refreshed_auth() {
        let (mut exporter, _controller) = ready_exporter("http://127.0.0.1:1").await;
        let (effect_handler, mut completions) = completion_harness();
        let WorkState::Publishing(mut publication) =
            start_two_packet_publication(&mut exporter, &effect_handler).await
        else {
            panic!("first publication should start");
        };
        exporter.auth.invalidate(
            publication
                .auth_generation
                .expect("source token generation"),
        );
        publication.request = Box::pin(async { Ok(()) });
        let deadline = Instant::now() + Duration::from_secs(1);
        tokio::time::timeout(
            Duration::from_secs(10),
            exporter.finish_shutdown_work(
                WorkState::Publishing(publication),
                deadline,
                &effect_handler,
            ),
        )
        .await
        .expect("authentication wait must be bounded")
        .expect("shutdown should finish");
        assert!(tokio::time::Instant::now() >= tokio::time::Instant::from_std(deadline));
        assert!(
            !expect_nack(&mut completions).await.permanent,
            "unsubmitted packets must be retryable"
        );
        let snapshots = exporter.metrics.terminal_snapshots();
        assert_metric(&snapshots, "success", "messages", 1);
        assert_metric(&snapshots, "refused", "messages", 1);
    }

    /// Scenario: Packet two succeeds or fails, with a third packet pending for HTTP 503, 400, and 413 failures.
    /// Guarantees: Failure prevents packet three from being sent; each input completes exactly once with correct retryability, NACK cause, and attempt telemetry.
    #[tokio::test]
    async fn split_publications_complete_once_and_record_each_attempt() {
        for final_status in [200, 503, 400, 401, 403, 408, 413, 429] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .with_priority(1)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(final_status))
                .with_priority(2)
                .expect(1)
                .mount(&server)
                .await;
            let (mut exporter, _controller) = ready_exporter(&server.uri()).await;
            let (effect_handler, mut completions) = completion_harness();
            let packet_count = if matches!(final_status, 503 | 400 | 413) {
                3
            } else {
                2
            };
            let work = start_split_publication(
                &mut exporter,
                &effect_handler,
                metrics_pdata(1),
                packet_count,
            )
            .await;
            let mut work = settle(&mut exporter, work, &effect_handler).await;
            for _ in 0..2 {
                let WorkState::Publishing(mut publication) = work else {
                    panic!("each packet must be published before input completion");
                };
                assert!(matches!(
                    completions.try_recv(),
                    Err(otel_arrow_dfe_channel::error::RecvError::Empty),
                ));
                let result =
                    tokio::time::timeout(Duration::from_secs(10), publication.request.as_mut())
                        .await
                        .expect("HTTP publication should finish");
                let completed = publication.complete(result, &mut exporter.metrics);
                let next = exporter.publication_completion(completed, &effect_handler);
                work = settle(&mut exporter, next, &effect_handler).await;
            }
            let WorkState::Notifying(completion) = work else {
                panic!("success or failure must resolve to one input completion");
            };
            completion
                .await
                .expect("input completion should be delivered");
            if final_status == 200 {
                expect_ack(&mut completions).await;
            } else {
                let nack = expect_nack(&mut completions).await;
                assert_eq!(nack.permanent, matches!(final_status, 400 | 413));
                assert_eq!(
                    nack.cause,
                    if matches!(final_status, 400 | 413) {
                        NackCause::Refused
                    } else {
                        NackCause::Unspecified
                    },
                    "HTTP {final_status}",
                );
            }
            let snapshots = exporter.metrics.terminal_snapshots();
            let successes = if final_status == 200 { 2 } else { 1 };
            assert_metric(&snapshots, "success", "messages", successes);
            assert_metric(&snapshots, "success", "items", successes);
            if final_status != 200 {
                let outcome = if matches!(final_status, 400 | 401 | 403 | 413 | 429) {
                    "refused"
                } else {
                    "failure"
                };
                assert_metric(&snapshots, outcome, "messages", 1);
            }
            assert!(matches!(
                completions.try_recv(),
                Err(otel_arrow_dfe_channel::error::RecvError::Empty),
            ));
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .expect("recorded requests")
                    .len(),
                2,
            );
        }
    }

    /// Scenario: Preparation encounters malformed input, a local clock failure, or invalid local configuration.
    /// Guarantees: Input errors are permanently refused, clock failures remain retryable, and local configuration errors are not blamed on the caller.
    #[tokio::test]
    async fn preparation_failures_distinguish_input_from_local_errors() {
        use bytes::Bytes;
        use otel_arrow_dfe_pdata::OtlpProtoBytes;

        let (mut exporter, _controller) = ready_exporter("http://127.0.0.1:1").await;
        let (effect_handler, mut completions) = completion_harness();
        let malformed = subscribe(
            OtapPdata::new_default(
                OtlpProtoBytes::ExportMetricsRequest(Bytes::from_static(&[0x0a])).into(),
            ),
            1,
        );
        let WorkState::Notifying(completion) =
            start_settled_publication(&mut exporter, malformed, &effect_handler).await
        else {
            panic!("invalid input must not start an HTTP request");
        };
        completion.await.expect("NACK should be delivered");
        let nack = expect_nack(&mut completions).await;
        assert!(nack.permanent);
        assert_eq!(nack.cause, NackCause::Refused);

        for (error, permanent) in [
            (PrepareError::SystemTime, false),
            (
                PrepareError::Mapping(MappingError::ReceiveTimeOverflow),
                false,
            ),
            (
                PrepareError::Encoding(encoder::EncodeError::TimestampOutOfRange {
                    field: "packet",
                    time_bucket: u64::MAX,
                    milliseconds: 0,
                }),
                false,
            ),
            (
                PrepareError::Mapping(MappingError::InvalidConfig("invalid account".to_string())),
                true,
            ),
        ] {
            let attempt = exporter.metrics.attempt(SignalType::Metrics);
            exporter
                .preparation_failure(attempt, error, metrics_pdata(2), &effect_handler)
                .await
                .expect("NACK should be delivered");
            let nack = expect_nack(&mut completions).await;
            assert_eq!(nack.permanent, permanent);
            assert_eq!(nack.cause, NackCause::Unspecified);
        }
        assert!(matches!(
            completions.try_recv(),
            Err(otel_arrow_dfe_channel::error::RecvError::Empty),
        ));
        let snapshots = exporter.metrics.terminal_snapshots();
        assert_metric(&snapshots, "refused", "messages", 1);
        assert_metric(&snapshots, "failure", "messages", 4);
    }

    /// Scenario: Ordinary OTLP, split OTLP, and dictionary-encoded OTAP inputs exceed the configured normalization/mapping budget.
    /// Guarantees: Each whole input is permanently refused exactly once without starting any packet publication.
    #[tokio::test]
    async fn refuses_mapping_budget_overflow_before_publication() {
        use super::super::publishing::test_support::{
            fragmented_request, gauge_point, gauge_request,
        };
        use bytes::Bytes;
        use otel_arrow_dfe_pdata::OtlpProtoBytes;
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{Gauge, metric};

        let request = gauge_request(vec![gauge_point(Vec::new(), 0); 64]);
        let fragment = metric::Data::Gauge(Gauge {
            data_points: vec![gauge_point(Vec::new(), 0); 64],
        });
        let fragmented = OtapPdata::new_default(
            OtlpProtoBytes::ExportMetricsRequest(Bytes::from(fragmented_request([
                fragment.clone(),
                fragment,
            ])))
            .into(),
        );
        let (mut exporter, _controller) = ready_exporter("http://127.0.0.1:1").await;
        Rc::make_mut(&mut exporter.mapping_config).max_mapping_bytes = 4096;
        let (effect_handler, mut completions) = completion_harness();
        for (index, data) in [otlp_pdata(request.clone()), otap_pdata(request), fragmented]
            .into_iter()
            .enumerate()
        {
            let WorkState::Notifying(completion) =
                start_settled_publication(&mut exporter, subscribe(data, index), &effect_handler)
                    .await
            else {
                panic!("an over-budget input must not start a publication");
            };
            completion.await.expect("NACK should be delivered");
            let nack = expect_nack(&mut completions).await;
            assert!(nack.permanent);
            assert_eq!(nack.cause, NackCause::Refused);
            assert!(matches!(
                completions.try_recv(),
                Err(otel_arrow_dfe_channel::error::RecvError::Empty),
            ));
        }
        assert_metric(
            &exporter.metrics.terminal_snapshots(),
            "refused",
            "messages",
            3,
        );
    }

    /// Scenario: Shutdown force-drains pdata while one publication is stalled beyond the hidden pipeline deadline, with completion delivery free or blocked.
    /// Guarantees: Only one request is in flight, force-drained pdata is retryably NACKed, the local timeout bounds
    /// publication work and completion backpressure, and the terminal state preserves the pipeline deadline.
    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_stalled_publication_and_force_drained_pdata() {
        for blocked_completions in [false, true] {
            let publisher_timeout = Duration::from_secs(60);
            let (provider, mut controller) = TestTokenProvider::new(Some("ready-token"));
            let (exporter, mut requests) =
                scripted_exporter(publisher_timeout, provider, stalled_request);
            let (effect_handler, mut completions) = if blocked_completions {
                blocked_completion_harness().await
            } else {
                completion_harness()
            };
            let (control_tx, pdata_tx, msg_chan) = message_channel(4);

            let driver = async {
                controller.wait_until_observed().await;
                pdata_tx
                    .send_async(metrics_pdata(1))
                    .await
                    .expect("first pdata should be queued");
                requests
                    .next()
                    .await
                    .expect("first pdata should start a publication");
                let request_started_at = tokio::time::Instant::now();
                pdata_tx
                    .send_async(metrics_pdata(2))
                    .await
                    .expect("second pdata should be buffered behind the active publication");
                // The pipeline deadline is hidden while the second input is force-drained.
                let deadline = (request_started_at + Duration::from_secs(30)).into_std();
                send_shutdown(&control_tx, deadline).await;
                if !blocked_completions {
                    loop {
                        let nack = expect_nack(&mut completions).await;
                        assert!(!nack.permanent);
                        if nack.reason.contains(SHUTDOWN_AT_CAPACITY_MESSAGE) {
                            break;
                        }
                    }
                }
                (deadline, request_started_at)
            };

            let (terminal_state, (deadline, request_started_at)) = run_exporter(
                exporter,
                msg_chan,
                effect_handler,
                Duration::from_secs(600),
                driver,
            )
            .await;
            assert_eq!(terminal_state.deadline(), deadline);
            assert_eq!(
                tokio::time::Instant::now(),
                request_started_at + publisher_timeout
            );
            assert!(
                requests.next().await.is_none(),
                "only one publication may be in flight"
            );
        }
    }

    /// Scenario: Shutdown drains two inputs without authentication while completion delivery is blocked.
    /// Guarantees: One local timeout bounds authentication waits and NACK backpressure across the entire drain,
    /// no publication starts, and the terminal pipeline deadline is unchanged.
    #[tokio::test(start_paused = true)]
    async fn shutdown_draining_shares_local_timeout_across_buffered_input() {
        let drain_timeout = Duration::from_secs(3);
        let (provider, _controller) = TestTokenProvider::new(None);
        let (exporter, mut requests) = scripted_exporter(drain_timeout, provider, stalled_request);
        let (effect_handler, _completions) = blocked_completion_harness().await;
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);
        for call_id in [1, 2] {
            pdata_tx
                .send_async(metrics_pdata(call_id))
                .await
                .expect("input should be buffered before shutdown");
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        send_shutdown(&control_tx, deadline).await;
        drop(pdata_tx);

        let started_at = tokio::time::Instant::now();
        let (terminal_state, ()) = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(10),
            async {},
        )
        .await;
        assert_eq!(started_at.elapsed(), drain_timeout);
        assert_eq!(terminal_state.deadline(), deadline);
        assert!(
            requests.next().await.is_none(),
            "no publication may start without credentials"
        );
    }

    /// Scenario: A request completes before shutdown while its ACK is blocked by a full completion channel.
    /// Guarantees: The blocked ACK remains pending work and cannot prevent the exporter from observing the deadline.
    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_completed_request_completion_backpressure() {
        let (provider, mut controller) = TestTokenProvider::new(Some("ready-token"));
        let (exporter, mut requests) = scripted_exporter(Duration::from_secs(60), provider, || {
            Box::pin(std::future::ready(Ok(())))
        });
        let (effect_handler, _completions) = blocked_completion_harness().await;
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);

        let driver = async {
            controller.wait_until_observed().await;
            pdata_tx
                .send_async(metrics_pdata(1))
                .await
                .expect("pdata should be queued");
            // The ready request resolves and queues its blocked ACK before the
            // exporter yields back to this driver.
            requests
                .next()
                .await
                .expect("pdata should start a publication");
            // Far ahead of the real clock the inbox checks.
            let deadline = (tokio::time::Instant::now() + Duration::from_secs(30)).into_std();
            send_shutdown(&control_tx, deadline).await;
            deadline
        };

        let (terminal_state, deadline) = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(600),
            driver,
        )
        .await;
        assert_eq!(terminal_state.deadline(), deadline);
        assert_eq!(
            tokio::time::Instant::now(),
            tokio::time::Instant::from_std(deadline)
        );
        assert!(
            requests.next().await.is_none(),
            "only one publication may start"
        );
    }

    /// Scenario: The token stream closes after HTTP 401 while refused pdata is buffered and shutdown begins.
    /// Guarantees: The exporter avoids a closed-stream busy loop, keeps shutdown responsive, and never reacquires or republishes the rejected token.
    #[tokio::test]
    async fn closed_token_stream_keeps_shutdown_responsive() {
        let server = MockServer::start().await;
        mock_post(&server, None, 401, 1).await;
        let (provider, mut controller) = TestTokenProvider::new(Some("stale-token"));
        let exporter = exporter(&server.uri(), provider);
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);

        let driver = async {
            controller.wait_until_observed().await;
            pdata_tx
                .send_async(metrics_pdata(1))
                .await
                .expect("initial pdata should be queued");
            let nack = expect_nack(&mut completions).await;
            assert!(!nack.permanent);
            pdata_tx
                .send_async(*nack.refused)
                .await
                .expect("replay should be queued");
            drop(controller);
            send_shutdown(&control_tx, Instant::now() + Duration::from_secs(60)).await;

            let nack = expect_nack(&mut completions).await;
            assert!(!nack.permanent);
            assert!(nack.reason.contains("bearer token unavailable"));
            drop(pdata_tx);
        };

        let _ = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(10),
            driver,
        )
        .await;
    }

    /// Scenario: HTTP 403 rejects a publication while the provider keeps its token stream open without publishing a replacement.
    /// Guarantees: The exporter retryably NACKs the input and publishes its replay without waiting for token refresh.
    #[tokio::test(start_paused = true)]
    async fn start_loop_replays_after_forbidden_without_auth_refresh() {
        let (provider, mut controller) = TestTokenProvider::new(Some("initial-token"));
        let rejected = Cell::new(false);
        let (exporter, requests) =
            scripted_exporter(Duration::from_secs(60), provider, move || {
                let result = if rejected.replace(true) {
                    Ok(())
                } else {
                    Err(PublishError::Response {
                        status: reqwest::StatusCode::FORBIDDEN,
                    })
                };
                Box::pin(async move { result })
            });
        let (effect_handler, mut completions) = completion_harness();
        let (control_tx, pdata_tx, msg_chan) = message_channel(4);

        let driver = async {
            controller.wait_until_observed().await;
            pdata_tx
                .send_async(metrics_pdata(1))
                .await
                .expect("initial pdata should be queued");
            let nack = expect_nack(&mut completions).await;
            assert!(!nack.permanent);
            assert!(nack.reason.contains("HTTP 403"));
            pdata_tx
                .send_async(*nack.refused)
                .await
                .expect("replay should be queued");
            expect_ack(&mut completions).await;

            send_shutdown(&control_tx, Instant::now()).await;
            drop(pdata_tx);
        };

        let _ = run_exporter(
            exporter,
            msg_chan,
            effect_handler,
            Duration::from_secs(10),
            driver,
        )
        .await;
        assert_eq!(requests.count().await, 2);
    }

    /// Scenario: The start loop receives a replay after HTTP 401 or 403 and the provider publishes refreshed auth.
    /// Guarantees: The exporter consumes refreshed auth and ACKs the same refused payload after either response.
    #[tokio::test]
    async fn start_loop_releases_replay_after_auth_refresh() {
        for status in [401, 403] {
            let server = MockServer::start().await;
            mock_post(&server, Some("stale-token"), status, 1).await;
            mock_post(&server, Some("fresh-token"), 200, 1).await;
            let (provider, mut controller) = TestTokenProvider::new(Some("stale-token"));
            let exporter = exporter(&server.uri(), provider);
            let (effect_handler, mut completions) = completion_harness();
            let (control_tx, pdata_tx, msg_chan) = message_channel(4);

            let driver = async {
                controller.wait_until_observed().await;
                pdata_tx
                    .send_async(metrics_pdata(1))
                    .await
                    .expect("initial pdata should be queued");
                let nack = expect_nack(&mut completions).await;
                assert!(!nack.permanent);
                assert!(nack.reason.contains(&format!("HTTP {status}")));
                pdata_tx
                    .send_async(*nack.refused)
                    .await
                    .expect("replay should be queued");
                controller.publish("fresh-token");
                controller.wait_until_observed().await;
                expect_ack(&mut completions).await;

                send_shutdown(&control_tx, Instant::now()).await;
                drop(pdata_tx);
            };

            let _ = run_exporter(
                exporter,
                msg_chan,
                effect_handler,
                Duration::from_secs(10),
                driver,
            )
            .await;
        }
    }
}
