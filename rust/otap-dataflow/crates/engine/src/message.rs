// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Message definitions for the pipeline engine.

use crate::clock;
use crate::control::{AckMsg, NackMsg, NodeControlMsg};
use crate::local::message::{LocalReceiver, LocalSender};
use crate::node_local_scheduler::NodeLocalSchedulerHandle;
use crate::shared::message::{SharedReceiver, SharedSender};
use crate::{Interests, ReceivedAtNode};
use otel_arrow_dfe_channel::error::{RecvError, SendError};
use otel_arrow_dfe_channel::mpsc;
use std::collections::VecDeque;
use std::future::Future;
use std::ops::Add;
use std::time::{Duration, Instant};

/// Maximum number of consecutive control messages delivered before the channel
/// forces one pdata attempt when pdata delivery is allowed.
const CONTROL_BURST_LIMIT: usize = 32;

/// Upper bound on queued control messages buffered or inspected in a single
/// pass while skipping stale periodic controls or looking ahead for `Shutdown`.
const MAX_CONTROL_LOOKAHEAD: usize = 256;

/// Grace period before synthesizing `Shutdown` when `pdata_rx` is closed and
/// empty while non-routine control traffic keeps arriving without an explicit
/// `Shutdown`.
const CLOSED_PDATA_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

const fn is_routine_periodic_control<PData>(msg: &NodeControlMsg<PData>) -> bool {
    matches!(
        msg,
        NodeControlMsg::TimerTick {} | NodeControlMsg::CollectTelemetry { .. }
    )
}

enum NormalControlPoll<PData> {
    Message(Message<PData>),
    LatchShutdown,
    YieldAndRetry,
    Empty,
}

/// Represents messages sent to nodes (receivers, processors, exporters, or connectors) within the
/// pipeline.
///
/// Messages are categorized as either pipeline data (`PData`) or control messages (`Control`).
#[derive(Debug, Clone)]
pub enum Message<PData> {
    /// A pipeline data message traversing the pipeline.
    PData(PData),

    /// A control message.
    Control(NodeControlMsg<PData>),
}

impl<Data> Message<Data> {
    /// Create a data message with the given payload.
    #[must_use]
    pub const fn data_msg(data: Data) -> Self {
        Message::PData(data)
    }

    /// Create a ACK control message with the given ID.
    #[must_use]
    pub const fn ack_ctrl_msg(ack: AckMsg<Data>) -> Self {
        Message::Control(NodeControlMsg::Ack(ack))
    }

    /// Create a NACK control message with the given ID and reason.
    #[must_use]
    pub const fn nack_ctrl_msg(nack: NackMsg<Data>) -> Self {
        Message::Control(NodeControlMsg::Nack(nack))
    }

    /// Creates a config control message with the given configuration.
    #[must_use]
    pub const fn config_ctrl_msg(config: serde_json::Value) -> Self {
        Message::Control(NodeControlMsg::Config { config })
    }

    /// Creates a timer tick control message.
    #[must_use]
    pub const fn timer_tick_ctrl_msg() -> Self {
        Message::Control(NodeControlMsg::TimerTick {})
    }

    /// Creates a shutdown control message with the given reason.
    #[must_use]
    pub fn shutdown_ctrl_msg(deadline: Instant, reason: &str) -> Self {
        Message::Control(NodeControlMsg::Shutdown {
            deadline,
            reason: reason.to_owned(),
        })
    }

    /// Checks if this message is a data message.
    #[must_use]
    pub const fn is_data(&self) -> bool {
        matches!(self, Message::PData(..))
    }

    /// Checks if this message is a control message.
    #[must_use]
    pub const fn is_control(&self) -> bool {
        matches!(self, Message::Control(..))
    }

    /// Checks if this message is a shutdown control message.
    #[must_use]
    pub const fn is_shutdown(&self) -> bool {
        matches!(self, Message::Control(NodeControlMsg::Shutdown { .. }))
    }
}

/// A generic channel Sender supporting both local and shared semantic (i.e. !Send and Send).
///
/// Rationale:
/// - Local nodes run on a single-threaded `LocalRuntime`, so it is safe for them to hold either a
///   local sender or a shared sender. This lets the engine select shared channels when any edge
///   requires `Send` (e.g. mixed local/shared fan-in) without extra wiring paths.
/// - Shared nodes keep `SharedSender` directly because their effect handlers must be `Send` to run
///   on multi-threaded executors (`tokio::spawn`). Wrapping in this enum would make them `!Send`
///   and introduce unnecessary branching on hot paths.
#[must_use = "A `Sender` is requested but not used."]
pub enum Sender<T> {
    /// Sender of a local channel.
    Local(LocalSender<T>),
    /// Sender of a shared channel.
    Shared(SharedSender<T>),
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        match self {
            Sender::Local(sender) => Sender::Local(sender.clone()),
            Sender::Shared(sender) => Sender::Shared(sender.clone()),
        }
    }
}

impl<T> Sender<T> {
    /// Creates a new local MPSC sender.
    pub const fn new_local_mpsc_sender(mpsc_sender: mpsc::Sender<T>) -> Self {
        Sender::Local(LocalSender::mpsc(mpsc_sender))
    }

    /// Sends a message to the channel.
    pub async fn send(&self, msg: T) -> Result<(), SendError<T>> {
        match self {
            Sender::Local(sender) => sender.send(msg).await,
            Sender::Shared(sender) => sender.send(msg).await,
        }
    }

    /// Attempts to send a message without awaiting.
    pub fn try_send(&self, msg: T) -> Result<(), SendError<T>> {
        match self {
            Sender::Local(sender) => sender.try_send(msg),
            Sender::Shared(sender) => sender.try_send(msg),
        }
    }
}

/// A generic channel Receiver supporting both local and shared semantic (i.e. !Send and Send).
///
/// See [`Sender`] for the rationale behind using the enum in local contexts while keeping shared
/// nodes on `SharedReceiver` directly.
pub enum Receiver<T> {
    /// Receiver of a local channel.
    Local(LocalReceiver<T>),
    /// Receiver of a shared channel.
    Shared(SharedReceiver<T>),
}

impl<T> Receiver<T> {
    /// Creates a new local MPMC receiver.
    #[must_use]
    pub const fn new_local_mpsc_receiver(mpsc_receiver: mpsc::Receiver<T>) -> Self {
        Receiver::Local(LocalReceiver::mpsc(mpsc_receiver))
    }

    /// Receives a message from the channel.
    pub async fn recv(&mut self) -> Result<T, RecvError> {
        match self {
            Receiver::Local(receiver) => receiver.recv().await,
            Receiver::Shared(receiver) => receiver.recv().await,
        }
    }

    /// Tries to receive a message from the channel.
    pub fn try_recv(&mut self) -> Result<T, RecvError> {
        match self {
            Receiver::Local(receiver) => receiver.try_recv(),
            Receiver::Shared(receiver) => receiver.try_recv(),
        }
    }

    /// Checks if the channel is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Receiver::Local(receiver) => receiver.is_empty(),
            Receiver::Shared(receiver) => receiver.is_empty(),
        }
    }

    /// Checks whether the receive side has observed channel closure.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        match self {
            Receiver::Local(receiver) => receiver.is_closed(),
            Receiver::Shared(receiver) => receiver.is_closed(),
        }
    }
}

/// Small private adapter trait used by [`InboxCore`].
///
/// The core receive state machine is shared by:
///
/// - local processor/exporter channels, which use [`Receiver`]
/// - shared exporter channels, which use [`SharedReceiver`]
///
/// Rather than duplicating the shutdown/fairness logic for each concrete
/// receiver flavor, the core is generic over this minimal interface. The trait
/// stays private because it is an implementation detail of the channel split,
/// not part of the engine's public channel API.
trait ChannelReceiver<T> {
    fn recv(&mut self) -> impl Future<Output = Result<T, RecvError>> + '_;

    fn try_recv(&mut self) -> Result<T, RecvError>;

    fn is_empty(&self) -> bool;

    fn is_closed(&self) -> bool;
}

impl<T> ChannelReceiver<T> for Receiver<T> {
    fn recv(&mut self) -> impl Future<Output = Result<T, RecvError>> + '_ {
        Receiver::recv(self)
    }

    fn try_recv(&mut self) -> Result<T, RecvError> {
        Receiver::try_recv(self)
    }

    fn is_empty(&self) -> bool {
        Receiver::is_empty(self)
    }

    fn is_closed(&self) -> bool {
        Receiver::is_closed(self)
    }
}

impl<T> ChannelReceiver<T> for SharedReceiver<T> {
    fn recv(&mut self) -> impl Future<Output = Result<T, RecvError>> + '_ {
        SharedReceiver::recv(self)
    }

    fn try_recv(&mut self) -> Result<T, RecvError> {
        SharedReceiver::try_recv(self)
    }

    fn is_empty(&self) -> bool {
        SharedReceiver::is_empty(self)
    }

    fn is_closed(&self) -> bool {
        SharedReceiver::is_closed(self)
    }
}

/// Shutdown-drain policy for [`InboxCore::recv_with_policy`].
///
/// Both processor and exporter channels share the same multiplexing and
/// shutdown machinery, but they intentionally diverge once shutdown has been
/// latched:
///
/// - processors keep honoring admission closure during drain, because
///   `accept_pdata()` is part of their existing engine-managed contract
/// - exporters force-drain already buffered channel data during drain, because
///   exporter-side admission is a self-managed operational choice rather than a
///   processor-style engine contract
///
/// This enum lets the shared core express that difference explicitly without
/// forking the whole receive loop.
#[derive(Clone, Copy)]
enum DrainPolicy {
    /// Respect the caller's admission flag even after shutdown has been
    /// latched.
    HonorAdmission,
    /// Continue to respect normal admission before shutdown, but once shutdown
    /// is latched, allow buffered `pdata` to drain even if admission is
    /// currently closed.
    ForceDrainDuringShutdown,
}

struct InboxCore<PData, ControlRx, PDataRx> {
    control_rx: Option<ControlRx>,
    pdata_rx: Option<PDataRx>,
    local_scheduler: Option<NodeLocalSchedulerHandle<PData>>,
    /// Once a Shutdown is seen, this is set to `Some(instant)` representing the drain deadline.
    shutting_down_deadline: Option<Instant>,
    /// Holds the ControlMsg::Shutdown until after we've drained pdata.
    pending_shutdown: Option<NodeControlMsg<PData>>,
    /// Non-routine controls preserved in FIFO order when skipping stale periodic
    /// controls or looking ahead for an explicit `Shutdown`.
    pending_controls: VecDeque<NodeControlMsg<PData>>,
    /// Deadline established when `pdata_rx` is first observed closed and empty
    /// while control messages remain queued without an explicit `Shutdown`.
    closed_pdata_deadline: Option<Instant>,
    /// Node ID for entry-frame stamping via `ReceivedAtNode`.
    node_id: usize,
    /// Node interests for entry-frame stamping via `ReceivedAtNode`.
    interests: Interests,
    /// Number of consecutive control messages delivered without a pdata message.
    consecutive_control: usize,
}

impl<PData, ControlRx, PDataRx> InboxCore<PData, ControlRx, PDataRx> {
    fn new(
        control_rx: ControlRx,
        pdata_rx: PDataRx,
        local_scheduler: Option<NodeLocalSchedulerHandle<PData>>,
        node_id: usize,
        interests: Interests,
    ) -> Self {
        Self {
            control_rx: Some(control_rx),
            pdata_rx: Some(pdata_rx),
            local_scheduler,
            shutting_down_deadline: None,
            pending_shutdown: None,
            pending_controls: VecDeque::new(),
            closed_pdata_deadline: None,
            node_id,
            interests,
            consecutive_control: 0,
        }
    }

    fn shutdown(&mut self) {
        self.shutting_down_deadline = None;
        self.pending_controls.clear();
        self.closed_pdata_deadline = None;
        self.consecutive_control = 0;
        if let Some(local_scheduler) = &self.local_scheduler {
            local_scheduler.begin_shutdown(clock::now());
        }
        drop(self.control_rx.take().expect("control_rx must exist"));
        drop(self.pdata_rx.take().expect("pdata_rx must exist"));
    }
}

impl<PData, ControlRx, PDataRx> InboxCore<PData, ControlRx, PDataRx>
where
    PData: ReceivedAtNode,
    ControlRx: ChannelReceiver<NodeControlMsg<PData>>,
    PDataRx: ChannelReceiver<PData>,
{
    fn control_message(&mut self, msg: NodeControlMsg<PData>) -> Message<PData> {
        self.consecutive_control = self.consecutive_control.saturating_add(1);
        Message::Control(msg)
    }

    fn pdata_message(&mut self, mut pdata: PData) -> Message<PData> {
        self.consecutive_control = 0;
        pdata.received_at_node(self.node_id, self.interests);
        Message::PData(pdata)
    }

    fn has_pending_control(&self) -> bool {
        !self.pending_controls.is_empty()
            || !self
                .control_rx
                .as_ref()
                .expect("control_rx must exist")
                .is_empty()
    }

    fn latch_shutdown(&mut self, deadline: Instant, reason: String) {
        if let Some(local_scheduler) = &self.local_scheduler {
            local_scheduler.begin_shutdown(clock::now());
        }
        self.closed_pdata_deadline = None;
        self.shutting_down_deadline = Some(deadline);
        self.pending_shutdown = Some(NodeControlMsg::Shutdown { deadline, reason });
    }

    fn closed_pdata_shutdown(&mut self) -> Message<PData> {
        let deadline = self
            .closed_pdata_deadline
            .unwrap_or_else(|| clock::now().add(CLOSED_PDATA_SHUTDOWN_GRACE));
        self.shutdown();
        Message::Control(NodeControlMsg::Shutdown {
            deadline,
            reason: "pdata channel closed".to_owned(),
        })
    }

    fn handle_normal_shutdown(
        &mut self,
        deadline: Instant,
        reason: String,
    ) -> NormalControlPoll<PData> {
        if deadline <= clock::now() {
            self.shutdown();
            return NormalControlPoll::Message(Message::Control(NodeControlMsg::Shutdown {
                deadline,
                reason,
            }));
        }
        self.latch_shutdown(deadline, reason);
        NormalControlPoll::LatchShutdown
    }

    /// Polls control messages in normal mode while bounding shutdown progress:
    ///
    /// - When `pdata_rx` is closed and empty, routine periodic controls
    ///   (`TimerTick`, `CollectTelemetry`) are skipped so they cannot postpone
    ///   synthetic shutdown indefinitely, non-routine controls remain in FIFO
    ///   order, and continuous non-routine traffic is bounded by
    ///   `CLOSED_PDATA_SHUTDOWN_GRACE`.
    /// - When the next control to deliver is a routine periodic control (even
    ///   while `pdata_rx` is still open), performs a bounded lookahead so an
    ///   explicit `Shutdown` queued behind stale periodic ticks is latched
    ///   immediately and those stale ticks are dropped.
    fn poll_normal_control(&mut self) -> Result<NormalControlPoll<PData>, RecvError> {
        let pdata_closed_and_empty = {
            let pdata_rx = self.pdata_rx.as_ref().expect("pdata_rx must exist");
            pdata_rx.is_closed() && pdata_rx.is_empty()
        };

        if pdata_closed_and_empty {
            let _ = self
                .closed_pdata_deadline
                .get_or_insert_with(|| clock::now().add(CLOSED_PDATA_SHUTDOWN_GRACE));
            self.pending_controls
                .retain(|msg| !is_routine_periodic_control(msg));
        } else if let Some(front) = self.pending_controls.front() {
            if !is_routine_periodic_control(front) {
                let msg = self
                    .pending_controls
                    .pop_front()
                    .expect("front control must exist");
                return Ok(NormalControlPoll::Message(self.control_message(msg)));
            }
        } else {
            match self
                .control_rx
                .as_mut()
                .expect("control_rx must exist")
                .try_recv()
            {
                Ok(NodeControlMsg::Shutdown { deadline, reason }) => {
                    return Ok(self.handle_normal_shutdown(deadline, reason));
                }
                Ok(msg) if is_routine_periodic_control(&msg) => {
                    self.pending_controls.push_back(msg);
                }
                Ok(msg) => {
                    return Ok(NormalControlPoll::Message(self.control_message(msg)));
                }
                Err(RecvError::Empty) => return Ok(NormalControlPoll::Empty),
                Err(e) => return Err(e),
            }
        }

        let mut scanned = 0usize;
        let mut closed_err = None;
        while scanned < MAX_CONTROL_LOOKAHEAD {
            if self.pending_controls.len() >= MAX_CONTROL_LOOKAHEAD {
                break;
            }
            let next = self
                .control_rx
                .as_mut()
                .expect("control_rx must exist")
                .try_recv();
            scanned += 1;
            match next {
                Ok(NodeControlMsg::Shutdown { deadline, reason }) => {
                    self.pending_controls
                        .retain(|msg| !is_routine_periodic_control(msg));
                    return Ok(self.handle_normal_shutdown(deadline, reason));
                }
                Ok(msg) => {
                    if pdata_closed_and_empty && is_routine_periodic_control(&msg) {
                        continue;
                    }
                    self.pending_controls.push_back(msg);
                }
                Err(RecvError::Empty) => break,
                Err(e) => {
                    closed_err = Some(e);
                    break;
                }
            }
        }

        let hit_scan_limit = scanned == MAX_CONTROL_LOOKAHEAD
            && closed_err.is_none()
            && !self
                .control_rx
                .as_ref()
                .expect("control_rx must exist")
                .is_empty();

        if let Some(dl) = self.closed_pdata_deadline
            && clock::now() >= dl
        {
            return Ok(NormalControlPoll::Message(self.closed_pdata_shutdown()));
        }

        if let Some(msg) = self.pending_controls.pop_front() {
            return Ok(NormalControlPoll::Message(self.control_message(msg)));
        }

        if let Some(err) = closed_err {
            if pdata_closed_and_empty {
                return Ok(NormalControlPoll::Message(self.closed_pdata_shutdown()));
            }
            return Err(err);
        }

        if pdata_closed_and_empty {
            if hit_scan_limit {
                return Ok(NormalControlPoll::YieldAndRetry);
            }
            return Ok(NormalControlPoll::Message(self.closed_pdata_shutdown()));
        }

        Ok(NormalControlPoll::Empty)
    }

    /// Returns whether shutdown draining is allowed to pull `pdata` from the
    /// bounded input channel.
    ///
    /// In normal operation, `accept_pdata` always controls admission. During
    /// shutdown, the answer becomes role-specific:
    ///
    /// - processors still honor `accept_pdata`
    /// - exporters switch to forced draining of already buffered channel data
    ///
    /// This method is the single point where that shutdown-time distinction is
    /// decided for the shared receive loop.
    fn shutdown_drain_accepts_pdata(accept_pdata: bool, policy: DrainPolicy) -> bool {
        accept_pdata || matches!(policy, DrainPolicy::ForceDrainDuringShutdown)
    }

    fn shutdown_drain_complete(&self) -> bool {
        let pdata_rx = self.pdata_rx.as_ref().expect("pdata_rx must exist");
        // Shutdown may only be released once no upstream sender can still
        // deliver more work into this inbox. Queue emptiness alone is not
        // sufficient because an upstream node can still finish one already
        // admitted message outside the channel and send it after we observe an
        // empty buffer.
        self.pending_controls.is_empty()
            && pdata_rx.is_closed()
            && pdata_rx.is_empty()
            && self
                .local_scheduler
                .as_ref()
                .map(NodeLocalSchedulerHandle::is_drained)
                .unwrap_or(true)
    }

    fn pop_local_due(&mut self, now: Instant) -> Option<Message<PData>> {
        self.local_scheduler
            .as_ref()
            .and_then(|scheduler| scheduler.pop_due(now))
            .map(|msg| self.control_message(msg))
    }

    fn next_local_expiry_sleep(&self, now: Instant) -> Option<clock::Sleep> {
        self.local_scheduler
            .as_ref()
            .and_then(NodeLocalSchedulerHandle::next_expiry)
            .filter(|when| *when > now)
            .map(clock::sleep_until)
    }

    async fn recv_with_policy(
        &mut self,
        accept_pdata: bool,
        drain_policy: DrainPolicy,
    ) -> Result<Message<PData>, RecvError> {
        let mut sleep_until_deadline: Option<clock::Sleep> = None;

        loop {
            if self.control_rx.is_none() || self.pdata_rx.is_none() {
                // Inbox has been shutdown
                return Err(RecvError::Closed);
            }

            // Draining mode: Shutdown pending
            if let Some(dl) = self.shutting_down_deadline {
                let drain_accepts_pdata =
                    Self::shutdown_drain_accepts_pdata(accept_pdata, drain_policy);

                if clock::now() >= dl {
                    let shutdown = self
                        .pending_shutdown
                        .take()
                        .expect("pending_shutdown must exist");
                    self.shutdown();
                    return Ok(Message::Control(shutdown));
                }

                // Once shutdown has been latched, the stored Shutdown is released
                // only after the bounded pdata backlog is empty. This keeps the
                // channel-level drain contract explicit: upstream work that was
                // already accepted into the channel gets a chance to run first.
                if self.shutdown_drain_complete() {
                    let shutdown = self
                        .pending_shutdown
                        .take()
                        .expect("pending_shutdown must exist");
                    self.shutdown();
                    return Ok(Message::Control(shutdown));
                }

                if sleep_until_deadline.is_none() {
                    // Create a sleep timer for the deadline
                    sleep_until_deadline = Some(clock::sleep_until(dl));
                }

                let now = clock::now();
                let mut sleep_until_local = self.next_local_expiry_sleep(now);

                // Even while draining we cap control preference. This prevents a
                // sustained Ack/Nack or shutdown-control burst from starving the
                // already buffered pdata that shutdown is trying to drain.
                if drain_accepts_pdata && self.consecutive_control >= CONTROL_BURST_LIMIT {
                    match self
                        .pdata_rx
                        .as_mut()
                        .expect("pdata_rx must exist")
                        .try_recv()
                    {
                        Ok(pdata) => return Ok(self.pdata_message(pdata)),
                        Err(RecvError::Closed) => {
                            if self.pending_controls.is_empty() {
                                let shutdown = self
                                    .pending_shutdown
                                    .take()
                                    .expect("pending_shutdown must exist");
                                self.shutdown();
                                return Ok(Message::Control(shutdown));
                            }
                        }
                        Err(RecvError::Empty) => {}
                    }
                }

                if let Some(msg) = self.pending_controls.pop_front() {
                    return Ok(self.control_message(msg));
                }

                if !self
                    .control_rx
                    .as_ref()
                    .expect("control_rx must exist")
                    .is_empty()
                {
                    match self
                        .control_rx
                        .as_mut()
                        .expect("control_rx must exist")
                        .try_recv()
                    {
                        Ok(msg) => return Ok(self.control_message(msg)),
                        Err(RecvError::Empty) => {}
                        Err(e) => return Err(e),
                    }
                }

                if let Some(msg) = self.pop_local_due(now) {
                    return Ok(msg);
                }

                // Drain pdata (gated by accept_pdata) and deliver control messages.
                // Honoring accept_pdata during draining lets stateful processors
                // receive Ack/Nack to reduce in-flight state and reopen capacity.
                if drain_accepts_pdata && self.consecutive_control >= CONTROL_BURST_LIMIT {
                    tokio::select! {
                        biased;

                        _ = sleep_until_deadline.as_mut().expect("sleep_until_deadline must exist") => {
                            let shutdown = self.pending_shutdown
                                .take()
                                .expect("pending_shutdown must exist");
                            self.shutdown();
                            return Ok(Message::Control(shutdown));
                        }

                        pdata = self.pdata_rx.as_mut().expect("pdata_rx must exist").recv() => match pdata {
                            Ok(pdata) => return Ok(self.pdata_message(pdata)),
                            Err(_) => {
                                let shutdown = self.pending_shutdown
                                    .take()
                                    .expect("pending_shutdown must exist");
                                self.shutdown();
                                return Ok(Message::Control(shutdown));
                            }
                        },

                        ctrl = self.control_rx.as_mut().expect("control_rx must exist").recv() => match ctrl {
                            Ok(msg) => return Ok(self.control_message(msg)),
                            Err(e) => return Err(e),
                        },

                        _ = async {
                            if let Some(delay) = sleep_until_local.as_mut() {
                                delay.await;
                            }
                        }, if sleep_until_local.is_some() => {
                            continue;
                        },

                        _ = async {
                            if let Some(local_scheduler) = self.local_scheduler.as_ref() {
                                local_scheduler.wait_for_change().await;
                            }
                        }, if self.local_scheduler.is_some() => {
                            continue;
                        },
                    }
                } else {
                    tokio::select! {
                        biased;

                        _ = sleep_until_deadline.as_mut().expect("sleep_until_deadline must exist") => {
                            let shutdown = self.pending_shutdown
                                .take()
                                .expect("pending_shutdown must exist");
                            self.shutdown();
                            return Ok(Message::Control(shutdown));
                        }

                        ctrl = self.control_rx.as_mut().expect("control_rx must exist").recv() => match ctrl {
                            Ok(msg) => return Ok(self.control_message(msg)),
                            Err(e) => return Err(e),
                        },

                        pdata = self.pdata_rx.as_mut().expect("pdata_rx must exist").recv(), if drain_accepts_pdata => match pdata {
                            Ok(pdata) => return Ok(self.pdata_message(pdata)),
                            Err(_) => {
                                let shutdown = self.pending_shutdown
                                    .take()
                                    .expect("pending_shutdown must exist");
                                self.shutdown();
                                return Ok(Message::Control(shutdown));
                            }
                        },

                        _ = async {
                            if let Some(delay) = sleep_until_local.as_mut() {
                                delay.await;
                            }
                        }, if sleep_until_local.is_some() => {
                            continue;
                        },

                        _ = async {
                            if let Some(local_scheduler) = self.local_scheduler.as_ref() {
                                local_scheduler.wait_for_change().await;
                            }
                        }, if self.local_scheduler.is_some() => {
                            continue;
                        },
                    }
                }
            }

            // Normal mode: no shutdown yet
            let now = clock::now();
            let mut sleep_until_local = self.next_local_expiry_sleep(now);

            if accept_pdata && self.consecutive_control >= CONTROL_BURST_LIMIT {
                match self
                    .pdata_rx
                    .as_mut()
                    .expect("pdata_rx must exist")
                    .try_recv()
                {
                    Ok(pdata) => return Ok(self.pdata_message(pdata)),
                    Err(RecvError::Closed) => {
                        if !self.has_pending_control() {
                            return Ok(self.closed_pdata_shutdown());
                        }
                    }
                    Err(RecvError::Empty) => {}
                }
            }

            if self.has_pending_control() {
                match self.poll_normal_control()? {
                    NormalControlPoll::Message(msg) => return Ok(msg),
                    NormalControlPoll::LatchShutdown => continue,
                    NormalControlPoll::YieldAndRetry => {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    NormalControlPoll::Empty => {}
                }
            }

            // When pdata is guarded (!accept_pdata) in normal mode and no
            // pending Shutdown was read from control_rx, detect a closed pdata
            // channel eagerly so we don't block forever on control-only select.
            // We only probe when the buffer is empty -- try_recv on an empty
            // channel distinguishes Closed from Empty without consuming data.
            if !accept_pdata
                && self
                    .pdata_rx
                    .as_ref()
                    .expect("pdata_rx must exist")
                    .is_empty()
                && let Err(RecvError::Closed) = self
                    .pdata_rx
                    .as_mut()
                    .expect("pdata_rx must exist")
                    .try_recv()
            {
                return Ok(self.closed_pdata_shutdown());
            }

            if let Some(msg) = self.pop_local_due(now) {
                return Ok(msg);
            }

            if accept_pdata && self.consecutive_control >= CONTROL_BURST_LIMIT {
                tokio::select! {
                    biased;

                    pdata = self.pdata_rx.as_mut().expect("pdata_rx must exist").recv() => {
                        match pdata {
                            Ok(pdata) => return Ok(self.pdata_message(pdata)),
                            Err(RecvError::Closed) => return Ok(self.closed_pdata_shutdown()),
                            Err(e) => return Err(e),
                        }
                        }

                    ctrl = self.control_rx.as_mut().expect("control_rx must exist").recv() => match ctrl {
                        Ok(NodeControlMsg::Shutdown { deadline, reason }) => {
                            // The first Shutdown is latched instead of returned
                            // immediately. That switches the channel into
                            // shutdown-drain mode, where it keeps delivering
                            // cleanup control and buffered pdata until either the
                            // backlog empties or the deadline expires.
                            match self.handle_normal_shutdown(deadline, reason) {
                                NormalControlPoll::Message(msg) => return Ok(msg),
                                NormalControlPoll::LatchShutdown => continue,
                                NormalControlPoll::YieldAndRetry | NormalControlPoll::Empty => {
                                    unreachable!("handle_normal_shutdown always returns Message or LatchShutdown")
                                }
                            }
                        }
                        Ok(msg) => return Ok(self.control_message(msg)),
                        Err(e)  => return Err(e),
                    },

                    _ = async {
                        if let Some(delay) = sleep_until_local.as_mut() {
                            delay.await;
                        }
                    }, if sleep_until_local.is_some() => {
                        continue;
                    },

                    _ = async {
                        if let Some(local_scheduler) = self.local_scheduler.as_ref() {
                            local_scheduler.wait_for_change().await;
                        }
                    }, if self.local_scheduler.is_some() => {
                        continue;
                    },
                }
            } else {
                tokio::select! {
                    biased;

                    ctrl = self.control_rx.as_mut().expect("control_rx must exist").recv() => match ctrl {
                        Ok(NodeControlMsg::Shutdown { deadline, reason }) => {
                            // Same shutdown latching as above, but in the
                            // control-preferred branch used when pdata admission
                            // is currently closed or control has not yet hit the
                            // fairness limit.
                            match self.handle_normal_shutdown(deadline, reason) {
                                NormalControlPoll::Message(msg) => return Ok(msg),
                                NormalControlPoll::LatchShutdown => continue,
                                NormalControlPoll::YieldAndRetry | NormalControlPoll::Empty => {
                                    unreachable!("handle_normal_shutdown always returns Message or LatchShutdown")
                                }
                            }
                        }
                        Ok(msg) => return Ok(self.control_message(msg)),
                        Err(e)  => return Err(e),
                    },

                    pdata = self.pdata_rx.as_mut().expect("pdata_rx must exist").recv(), if accept_pdata => {
                        match pdata {
                            Ok(pdata) => return Ok(self.pdata_message(pdata)),
                            Err(RecvError::Closed) => return Ok(self.closed_pdata_shutdown()),
                            Err(e) => return Err(e),
                        }
                    },

                    _ = async {
                        if let Some(delay) = sleep_until_local.as_mut() {
                            delay.await;
                        }
                    }, if sleep_until_local.is_some() => {
                        continue;
                    },

                    _ = async {
                        if let Some(local_scheduler) = self.local_scheduler.as_ref() {
                            local_scheduler.wait_for_change().await;
                        }
                    }, if self.local_scheduler.is_some() => {
                        continue;
                    }
                }
            }
        }
    }
}

/// Processor-facing receive channel.
///
/// This preserves the existing processor contract: pdata admission is
/// controlled by the engine via `accept_pdata()`, and the admission guard
/// remains authoritative during shutdown draining.
pub struct ProcessorInbox<PData> {
    core: InboxCore<PData, Receiver<NodeControlMsg<PData>>, Receiver<PData>>,
}

impl<PData> ProcessorInbox<PData> {
    /// Creates a new processor inbox.
    #[must_use]
    pub fn new(
        control_rx: Receiver<NodeControlMsg<PData>>,
        pdata_rx: Receiver<PData>,
        node_id: usize,
        interests: Interests,
    ) -> Self {
        Self {
            core: InboxCore::new(control_rx, pdata_rx, None, node_id, interests),
        }
    }

    /// Creates a new processor inbox with an explicit processor-local scheduler.
    #[must_use]
    pub(crate) fn new_with_local_scheduler(
        control_rx: Receiver<NodeControlMsg<PData>>,
        pdata_rx: Receiver<PData>,
        local_scheduler: NodeLocalSchedulerHandle<PData>,
        node_id: usize,
        interests: Interests,
    ) -> Self {
        Self {
            core: InboxCore::new(
                control_rx,
                pdata_rx,
                Some(local_scheduler),
                node_id,
                interests,
            ),
        }
    }
}

impl<PData: ReceivedAtNode> ProcessorInbox<PData> {
    /// Receives the next message while honoring the current processor
    /// admission state, including during shutdown draining.
    pub async fn recv_when(&mut self, accept_pdata: bool) -> Result<Message<PData>, RecvError> {
        self.core
            .recv_with_policy(accept_pdata, DrainPolicy::HonorAdmission)
            .await
    }
}

/// Exporter-facing receive channel.
///
/// Exporters own their receive loop directly. During shutdown draining,
/// buffered pdata is force-drained even when the exporter has temporarily
/// closed normal pdata admission.
pub struct ExporterInbox<
    PData,
    ControlRx = Receiver<NodeControlMsg<PData>>,
    PDataRx = Receiver<PData>,
> {
    core: InboxCore<PData, ControlRx, PDataRx>,
}

impl<PData, ControlRx, PDataRx> ExporterInbox<PData, ControlRx, PDataRx> {
    #[must_use]
    pub(crate) fn new_internal(
        control_rx: ControlRx,
        pdata_rx: PDataRx,
        node_id: usize,
        interests: Interests,
    ) -> Self {
        Self {
            core: InboxCore::new(control_rx, pdata_rx, None, node_id, interests),
        }
    }
}

#[allow(private_bounds)]
impl<PData, ControlRx, PDataRx> ExporterInbox<PData, ControlRx, PDataRx>
where
    PData: ReceivedAtNode,
    ControlRx: ChannelReceiver<NodeControlMsg<PData>>,
    PDataRx: ChannelReceiver<PData>,
{
    pub(crate) async fn recv_internal(&mut self) -> Result<Message<PData>, RecvError> {
        self.recv_when_internal(true).await
    }

    pub(crate) async fn recv_when_internal(
        &mut self,
        accept_pdata: bool,
    ) -> Result<Message<PData>, RecvError> {
        self.core
            .recv_with_policy(accept_pdata, DrainPolicy::ForceDrainDuringShutdown)
            .await
    }
}

impl<PData> ExporterInbox<PData> {
    /// Creates a new exporter inbox.
    #[must_use]
    pub fn new(
        control_rx: Receiver<NodeControlMsg<PData>>,
        pdata_rx: Receiver<PData>,
        node_id: usize,
        interests: Interests,
    ) -> Self {
        Self::new_internal(control_rx, pdata_rx, node_id, interests)
    }
}

impl<PData: ReceivedAtNode> ExporterInbox<PData> {
    /// Receives the next message with pdata admission enabled.
    pub async fn recv(&mut self) -> Result<Message<PData>, RecvError> {
        self.recv_internal().await
    }

    /// Receives the next message. During shutdown draining, buffered pdata is
    /// drained even if normal exporter admission is currently closed.
    pub async fn recv_when(&mut self, accept_pdata: bool) -> Result<Message<PData>, RecvError> {
        self.recv_when_internal(accept_pdata).await
    }
}

/// Send-friendly exporter inbox type for shared exporter runtimes.
pub(crate) type SharedExporterInbox<PData> =
    ExporterInbox<PData, SharedReceiver<NodeControlMsg<PData>>, SharedReceiver<PData>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WakeupError;
    use crate::local::message::LocalReceiver;
    use crate::testing::TestMsg;
    use otel_arrow_dfe_channel::mpsc;
    use std::time::Duration;

    fn local_processor_inbox(
        wakeup_capacity: usize,
    ) -> (
        mpsc::Sender<NodeControlMsg<TestMsg>>,
        mpsc::Sender<TestMsg>,
        NodeLocalSchedulerHandle<TestMsg>,
        ProcessorInbox<TestMsg>,
    ) {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(64);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(64);
        let scheduler = NodeLocalSchedulerHandle::new(64, wakeup_capacity);
        let inbox = ProcessorInbox::new_with_local_scheduler(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            scheduler.clone(),
            7,
            Interests::empty(),
        );
        (control_tx, pdata_tx, scheduler, inbox)
    }

    /// Scenario: a processor-local delayed resume is scheduled for immediate
    /// delivery while the processor inbox is otherwise idle.
    /// Guarantees: the inbox surfaces the due retained payload as
    /// `NodeControlMsg::ResumeData` with the original deadline, payload, and
    /// scheduler-assigned resume id.
    #[tokio::test]
    async fn processor_inbox_emits_due_delayed_resume_as_control_message() {
        let (_control_tx, _pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        let when = Instant::now();
        let resume_id = scheduler
            .requeue_later(when, Box::new(TestMsg::new("delayed")))
            .expect("delayed resume should schedule");

        let message = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("inbox should wake")
            .expect("message should arrive");
        assert!(matches!(
            message,
            Message::Control(NodeControlMsg::ResumeData {
                when: observed,
                data,
                resume_id: observed_id,
            }) if observed == when
                && *data == TestMsg::new("delayed")
                && observed_id == resume_id
        ));
    }

    /// Scenario: a processor-local wakeup is scheduled for immediate delivery
    /// while the processor inbox is otherwise idle.
    /// Guarantees: the inbox surfaces the due wakeup as
    /// `NodeControlMsg::Wakeup` with the scheduled slot, deadline, and
    /// accepted revision.
    #[tokio::test]
    async fn processor_inbox_emits_due_wakeup_as_control_message() {
        let (_control_tx, _pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        let when = Instant::now();
        let outcome = scheduler
            .set_wakeup(crate::control::WakeupSlot(0), when)
            .expect("wakeup should schedule");
        let revision = outcome.revision();

        let message = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("inbox should wake")
            .expect("message should arrive");
        assert!(matches!(
            message,
            Message::Control(NodeControlMsg::Wakeup {
                slot: crate::control::WakeupSlot(0),
                when: observed,
                revision: observed_revision,
            }) if observed == when && observed_revision == revision
        ));
    }

    /// Scenario: a processor inbox has pending pdata and a burst of due
    /// processor-local delayed resumes.
    /// Guarantees: delayed resumes participate in the existing control
    /// fairness policy, so pdata is eventually delivered instead of starving.
    #[tokio::test]
    async fn processor_inbox_delayed_resume_preserves_control_fairness() {
        let (_control_tx, pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        pdata_tx
            .send_async(TestMsg::new("pdata"))
            .await
            .expect("pdata should enqueue");
        let when = Instant::now();
        for idx in 0..40 {
            let _resume_id = scheduler
                .requeue_later(when, Box::new(TestMsg::new(format!("delayed-{idx}"))))
                .expect("delayed resume should schedule");
        }

        let mut delayed = 0usize;
        let mut saw_pdata = false;
        while delayed <= CONTROL_BURST_LIMIT {
            match inbox.recv_when(true).await.expect("message should arrive") {
                Message::PData(TestMsg(value)) => {
                    assert_eq!(value, "pdata");
                    saw_pdata = true;
                    break;
                }
                Message::Control(NodeControlMsg::ResumeData { .. }) => {
                    delayed += 1;
                }
                other => panic!("unexpected message {other:?}"),
            }
        }

        assert!(
            saw_pdata,
            "pdata should not starve behind processor-local delayed resumes"
        );
    }

    /// Scenario: a processor inbox has both pending pdata and a burst of due
    /// processor-local wakeups.
    /// Guarantees: wakeups still count as ordinary control traffic for the
    /// existing fairness policy, so pdata is eventually delivered instead of
    /// starving behind an unbounded wakeup burst.
    #[tokio::test]
    async fn processor_inbox_wakeup_preserves_control_fairness() {
        let (_control_tx, pdata_tx, scheduler, mut inbox) = local_processor_inbox(64);
        pdata_tx
            .send_async(TestMsg::new("pdata"))
            .await
            .expect("pdata should enqueue");
        let when = Instant::now();
        for slot in 0..40 {
            let _ = scheduler
                .set_wakeup(crate::control::WakeupSlot(slot), when)
                .expect("wakeup should schedule");
        }

        let mut wakeups = 0usize;
        let mut saw_pdata = false;
        while wakeups <= CONTROL_BURST_LIMIT {
            match inbox.recv_when(true).await.expect("message should arrive") {
                Message::PData(TestMsg(value)) => {
                    assert_eq!(value, "pdata");
                    saw_pdata = true;
                    break;
                }
                Message::Control(NodeControlMsg::Wakeup { .. }) => {
                    wakeups += 1;
                }
                other => panic!("unexpected message {other:?}"),
            }
        }

        assert!(
            saw_pdata,
            "pdata should not starve behind processor-local wakeups"
        );
    }

    /// Scenario: a normal control message is already buffered in the processor
    /// inbox when a processor-local wakeup also becomes due.
    /// Guarantees: the buffered control message is delivered first, and the
    /// due wakeup follows as ordinary control traffic rather than bypassing the
    /// existing control queue.
    #[tokio::test]
    async fn processor_inbox_keeps_buffered_control_ahead_of_due_wakeups() {
        let (control_tx, _pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        let when = Instant::now();

        control_tx
            .send_async(NodeControlMsg::Config {
                config: serde_json::json!({"mode": "keep-control-order"}),
            })
            .await
            .expect("config should enqueue");
        let outcome = scheduler
            .set_wakeup(crate::control::WakeupSlot(0), when)
            .expect("wakeup should schedule");
        let revision = outcome.revision();

        let first = inbox.recv_when(true).await.expect("message should arrive");
        assert!(matches!(
            first,
            Message::Control(NodeControlMsg::Config { .. })
        ));

        let second = inbox.recv_when(true).await.expect("message should arrive");
        assert!(matches!(
            second,
            Message::Control(NodeControlMsg::Wakeup {
                slot: crate::control::WakeupSlot(0),
                when: observed,
                revision: observed_revision,
            }) if observed == when && observed_revision == revision
        ));
    }

    /// Scenario: shutdown has been latched and the processor-local scheduler
    /// receives a new delayed-resume request while the inbox is draining.
    /// Guarantees: new delayed resumes are rejected after shutdown latch and
    /// the caller receives the original retained payload back.
    #[tokio::test]
    async fn processor_inbox_rejects_delayed_resumes_after_shutdown_latch() {
        let (control_tx, pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        pdata_tx
            .send_async(TestMsg::new("buffered"))
            .await
            .expect("pdata should enqueue");
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "shutdown".to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        control_tx
            .send_async(NodeControlMsg::Config {
                config: serde_json::json!({"mode": "draining"}),
            })
            .await
            .expect("config should enqueue");

        let first = inbox
            .recv_when(false)
            .await
            .expect("control should arrive after shutdown latch");
        assert!(matches!(
            first,
            Message::Control(NodeControlMsg::Config { .. })
        ));

        let rejected = scheduler
            .requeue_later(Instant::now(), Box::new(TestMsg::new("rejected")))
            .expect_err("shutdown should reject new delayed resumes");
        assert_eq!(*rejected, TestMsg::new("rejected"));
    }

    /// Scenario: shutdown has been latched and the processor-local scheduler
    /// receives a new wakeup request while the inbox is draining buffered
    /// messages.
    /// Guarantees: new wakeup requests are rejected with
    /// `WakeupError::ShuttingDown` once shutdown has been latched.
    #[tokio::test]
    async fn processor_inbox_rejects_wakeups_after_shutdown_latch() {
        let (control_tx, pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        pdata_tx
            .send_async(TestMsg::new("buffered"))
            .await
            .expect("pdata should enqueue");
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "shutdown".to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        control_tx
            .send_async(NodeControlMsg::Config {
                config: serde_json::json!({"mode": "draining"}),
            })
            .await
            .expect("config should enqueue");

        let first = inbox
            .recv_when(false)
            .await
            .expect("control should arrive after shutdown latch");
        assert!(matches!(
            first,
            Message::Control(NodeControlMsg::Config { .. })
        ));
        assert_eq!(
            scheduler.set_wakeup(crate::control::WakeupSlot(1), Instant::now()),
            Err(WakeupError::ShuttingDown)
        );
    }

    /// Scenario: shutdown is latched while the processor-local scheduler still
    /// holds a future delayed resume.
    /// Guarantees: pending delayed resumes become immediately available as
    /// `ResumeData` control traffic with their original resume ids before the
    /// latched shutdown is delivered.
    #[tokio::test]
    async fn processor_inbox_returns_pending_delayed_resumes_on_shutdown_latch() {
        let (control_tx, _pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        let original_when = Instant::now() + Duration::from_secs(60);
        let resume_id = scheduler
            .requeue_later(original_when, Box::new(TestMsg::new("delayed")))
            .expect("delayed resume should schedule");
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "shutdown".to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        control_tx
            .send_async(NodeControlMsg::Config {
                config: serde_json::json!({"drain": true}),
            })
            .await
            .expect("config should enqueue");

        let first = inbox
            .recv_when(false)
            .await
            .expect("control should arrive after shutdown latch");
        assert!(matches!(
            first,
            Message::Control(NodeControlMsg::Config { .. })
        ));

        let resumed = inbox
            .recv_when(false)
            .await
            .expect("delayed resume should return immediately during shutdown");
        assert!(matches!(
            resumed,
            Message::Control(NodeControlMsg::ResumeData {
                when,
                data,
                resume_id: observed_id,
            }) if when < original_when
                && *data == TestMsg::new("delayed")
                && observed_id == resume_id
        ));

        let shutdown = inbox
            .recv_when(false)
            .await
            .expect("shutdown should follow once the delayed resume drains");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { .. })
        ));
    }

    /// Scenario: a processor-local wakeup is pending when shutdown is latched
    /// and the inbox still has buffered pdata to drain.
    /// Guarantees: pending wakeups are dropped immediately on shutdown latch,
    /// buffered pdata still drains according to the inbox contract, and the
    /// latched shutdown is delivered after draining completes.
    #[tokio::test]
    async fn processor_inbox_drops_pending_wakeups_on_shutdown_latch() {
        let (control_tx, pdata_tx, scheduler, mut inbox) = local_processor_inbox(4);
        pdata_tx
            .send_async(TestMsg::new("buffered"))
            .await
            .expect("pdata should enqueue");
        let _ = scheduler
            .set_wakeup(crate::control::WakeupSlot(2), Instant::now())
            .expect("wakeup should schedule");
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "shutdown".to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        control_tx
            .send_async(NodeControlMsg::Config {
                config: serde_json::json!({"drop": true}),
            })
            .await
            .expect("config should enqueue");

        let first = inbox
            .recv_when(false)
            .await
            .expect("control should arrive after shutdown latch");
        assert!(matches!(
            first,
            Message::Control(NodeControlMsg::Config { .. })
        ));

        let drained = inbox
            .recv_when(true)
            .await
            .expect("buffered pdata should drain");
        assert!(matches!(drained, Message::PData(TestMsg(ref value)) if value == "buffered"));

        let shutdown = inbox
            .recv_when(true)
            .await
            .expect("shutdown should follow drain");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { .. })
        ));
    }

    /// Scenario: an exporter has latched shutdown, its bounded inbox is
    /// temporarily empty, but an upstream sender is still alive and may still
    /// forward one already-admitted message later.
    /// Guarantees: the exporter does not release the latched shutdown on queue
    /// emptiness alone; it stays alive until that late pdata arrives and the
    /// upstream channel closes.
    #[tokio::test]
    async fn exporter_inbox_waits_for_upstream_closure_before_shutdown() {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(16);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            9,
            Interests::empty(),
        );

        let requested_deadline = Instant::now() + Duration::from_secs(1);
        let requested_reason = "shutdown";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");

        let pending = tokio::time::timeout(Duration::from_millis(20), inbox.recv_when(false)).await;
        assert!(
            pending.is_err(),
            "shutdown should stay latched while upstream senders can still deliver pdata"
        );

        pdata_tx
            .send_async(TestMsg::new("late"))
            .await
            .expect("late pdata should enqueue");

        let drained = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
            .await
            .expect("late pdata should unblock the exporter inbox")
            .expect("late pdata should drain");
        assert!(matches!(drained, Message::PData(TestMsg(ref value)) if value == "late"));

        drop(pdata_tx);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
            .await
            .expect("shutdown should follow once upstream closes")
            .expect("shutdown control should arrive");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }

    /// Scenario: a short Shutdown deadline (150ms) is latched while pdata batches are
    /// queued, the node drains them via `recv_when(false)`, and upstream closes.
    /// Guarantees: the inbox returns the original `Shutdown` with the exact
    /// requested 150ms deadline rather than replacing it with a 1s fallback.
    #[tokio::test]
    async fn exporter_inbox_preserves_requested_shutdown_deadline_after_drain_and_closure() {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(16);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            10,
            Interests::empty(),
        );

        pdata_tx
            .send_async(TestMsg::new("queued-1"))
            .await
            .expect("first pdata should enqueue");
        pdata_tx
            .send_async(TestMsg::new("queued-2"))
            .await
            .expect("second pdata should enqueue");

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();
        let requested_deadline = sim_clock.now() + Duration::from_millis(150);
        let requested_reason = "graceful-150ms";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");

        let first = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
            .await
            .expect("first queued pdata should drain")
            .expect("first pdata should arrive");
        assert!(matches!(first, Message::PData(TestMsg(ref value)) if value == "queued-1"));

        let second = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
            .await
            .expect("second queued pdata should drain")
            .expect("second pdata should arrive");
        assert!(matches!(second, Message::PData(TestMsg(ref value)) if value == "queued-2"));

        drop(pdata_tx);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
            .await
            .expect("shutdown should follow once upstream closes")
            .expect("shutdown control should arrive");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }

    /// Scenario: `Shutdown` is queued in `control_rx` and the upstream `pdata`
    /// sender closes before the node calls `recv_when(false)`.
    /// Guarantees: the queued `Shutdown` and its requested deadline are honored
    /// rather than being bypassed by `closed_pdata_shutdown()`.
    #[tokio::test]
    async fn exporter_inbox_reads_queued_shutdown_when_pdata_already_closed() {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(16);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            11,
            Interests::empty(),
        );

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();
        let requested_deadline = sim_clock.now() + Duration::from_millis(150);
        let requested_reason = "queued-shutdown";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        drop(pdata_tx);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
            .await
            .expect("shutdown should arrive")
            .expect("shutdown control should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }

    /// Scenario: `consecutive_control` reaches `CONTROL_BURST_LIMIT`, `pdata`
    /// closes, and `accept_pdata` reopens while controls and `Shutdown` are queued.
    /// Guarantees: queued controls and the requested `Shutdown` deadline are
    /// delivered before synthesizing `closed_pdata_shutdown()`.
    #[tokio::test]
    async fn exporter_inbox_drains_queued_controls_and_shutdown_at_burst_limit() {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(64);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            12,
            Interests::empty(),
        );

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();

        for i in 0..CONTROL_BURST_LIMIT {
            control_tx
                .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new(format!(
                    "pre-{i}"
                )))))
                .await
                .expect("pre-burst ack should enqueue");
            let msg = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
                .await
                .expect("pre-burst ack should arrive")
                .expect("pre-burst ack should succeed");
            assert!(matches!(msg, Message::Control(NodeControlMsg::Ack(_))));
        }

        for i in 0..3 {
            control_tx
                .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new(format!(
                    "post-{i}"
                )))))
                .await
                .expect("post-burst ack should enqueue");
        }
        let requested_deadline = sim_clock.now() + Duration::from_millis(150);
        let requested_reason = "burst-shutdown";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        drop(pdata_tx);

        for i in 0..3 {
            let msg = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
                .await
                .expect("queued ack should arrive at burst limit")
                .expect("queued ack should succeed");
            assert!(
                matches!(msg, Message::Control(NodeControlMsg::Ack(ack)) if ack.accepted.0 == format!("post-{i}"))
            );
        }

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("queued shutdown should arrive")
            .expect("queued shutdown should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }

    /// Scenario: `pdata` closes without an explicit `Shutdown` while periodic
    /// `TimerTick` and `CollectTelemetry` messages are queued ahead of it (and
    /// continue arriving).
    /// Guarantees: stale routine periodic controls are skipped immediately and
    /// `closed_pdata_shutdown()` is returned instead of stalling indefinitely.
    #[tokio::test]
    async fn exporter_inbox_skips_routine_periodic_controls_when_pdata_closes() {
        use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(64);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            15,
            Interests::empty(),
        );

        let (metrics_tx, _metrics_rx) = flume::unbounded();
        let reporter = MetricsReporter::new(metrics_tx);

        for i in 0..40 {
            let msg = if i % 5 == 0 {
                NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter.clone(),
                }
            } else {
                NodeControlMsg::TimerTick {}
            };
            control_tx
                .send_async(msg)
                .await
                .expect("routine periodic control should enqueue");
        }
        drop(pdata_tx);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("synthetic shutdown should not stall behind periodic controls")
            .expect("synthetic shutdown should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { ref reason, .. })
                if reason == "pdata channel closed"
        ));
    }

    /// Scenario: `pdata` closes while `TimerTick`s are interleaved with `Ack`s
    /// and an explicit `Shutdown` at the end of the control queue (including
    /// beyond `CONTROL_BURST_LIMIT`).
    /// Guarantees: stale `TimerTick`s are skipped, all queued `Ack`s are
    /// delivered in FIFO order, and the explicit `Shutdown` deadline is kept.
    #[tokio::test]
    async fn exporter_inbox_skips_ticks_but_preserves_acks_and_shutdown_on_pdata_close() {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(64);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            16,
            Interests::empty(),
        );

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();

        for i in 0..CONTROL_BURST_LIMIT {
            control_tx
                .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new(format!(
                    "pre-{i}"
                )))))
                .await
                .expect("pre-burst ack should enqueue");
            let msg = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(false))
                .await
                .expect("pre-burst ack should arrive")
                .expect("pre-burst ack should succeed");
            assert!(matches!(msg, Message::Control(NodeControlMsg::Ack(_))));
        }

        control_tx
            .send_async(NodeControlMsg::TimerTick {})
            .await
            .expect("tick before ack-0 should enqueue");
        control_tx
            .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new("post-0"))))
            .await
            .expect("post-0 ack should enqueue");
        control_tx
            .send_async(NodeControlMsg::TimerTick {})
            .await
            .expect("tick before ack-1 should enqueue");
        control_tx
            .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new("post-1"))))
            .await
            .expect("post-1 ack should enqueue");
        let requested_deadline = sim_clock.now() + Duration::from_millis(150);
        let requested_reason = "explicit-after-ticks";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        drop(pdata_tx);

        for expected in ["post-0", "post-1"] {
            let msg = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
                .await
                .expect("queued ack should arrive")
                .expect("queued ack should succeed");
            assert!(
                matches!(msg, Message::Control(NodeControlMsg::Ack(ack)) if ack.accepted.0 == expected),
                "expected ack {expected} in FIFO order"
            );
        }

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("explicit shutdown should arrive")
            .expect("explicit shutdown should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }

    /// Scenario: `pdata` is still open while a backlog of `TimerTick`s and a
    /// `CollectTelemetry` message sit ahead of an `Ack` and an explicit
    /// `Shutdown` in `control_rx`.
    /// Guarantees: the lookahead latches `Shutdown` immediately, drops the
    /// obsolete periodic controls ahead of it, preserves the `Ack` in order,
    /// drains buffered `pdata`, and honors the original `Shutdown` deadline.
    #[tokio::test]
    async fn exporter_inbox_latches_shutdown_behind_queued_ticks_while_pdata_open() {
        use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(64);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            17,
            Interests::empty(),
        );

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();
        let (metrics_tx, _metrics_rx) = flume::unbounded();
        let reporter = MetricsReporter::new(metrics_tx);

        pdata_tx
            .send_async(TestMsg::new("buffered-pdata"))
            .await
            .expect("buffered pdata should enqueue");
        for _ in 0..20 {
            control_tx
                .send_async(NodeControlMsg::TimerTick {})
                .await
                .expect("tick should enqueue");
        }
        control_tx
            .send_async(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            })
            .await
            .expect("telemetry should enqueue");
        control_tx
            .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new("keep-ack"))))
            .await
            .expect("ack should enqueue");
        for _ in 0..20 {
            control_tx
                .send_async(NodeControlMsg::TimerTick {})
                .await
                .expect("trailing tick should enqueue");
        }
        let requested_deadline = sim_clock.now() + Duration::from_millis(120);
        let requested_reason = "shutdown-behind-overload";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");

        let first = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("preserved ack should arrive first")
            .expect("ack receive should succeed");
        assert!(
            matches!(first, Message::Control(NodeControlMsg::Ack(ref ack)) if ack.accepted.0 == "keep-ack"),
            "expected preserved ack, got {first:?}"
        );

        let second = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("buffered pdata should drain")
            .expect("pdata receive should succeed");
        assert!(matches!(second, Message::PData(TestMsg(ref value)) if value == "buffered-pdata"));

        drop(pdata_tx);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("explicit shutdown should arrive")
            .expect("shutdown receive should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }

    /// Scenario: `pdata` closes without an explicit `Shutdown`, and non-routine
    /// `Ack` messages continue arriving past `CLOSED_PDATA_SHUTDOWN_GRACE`.
    /// Guarantees: `Ack`s are delivered during the grace window, and once the
    /// grace deadline expires `closed_pdata_shutdown()` bounds shutdown progress.
    #[tokio::test]
    async fn exporter_inbox_bounds_non_routine_controls_after_pdata_close() {
        let (control_tx, control_rx) = mpsc::Channel::<NodeControlMsg<TestMsg>>::new(64);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            18,
            Interests::empty(),
        );

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();
        let expected_deadline = sim_clock.now() + CLOSED_PDATA_SHUTDOWN_GRACE;

        control_tx
            .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new("ack-0"))))
            .await
            .expect("ack-0 should enqueue");
        control_tx
            .send_async(NodeControlMsg::Ack(AckMsg::new(TestMsg::new("ack-1"))))
            .await
            .expect("ack-1 should enqueue");
        drop(pdata_tx);

        let first = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("ack-0 should arrive before grace deadline")
            .expect("ack-0 receive should succeed");
        assert!(
            matches!(first, Message::Control(NodeControlMsg::Ack(ack)) if ack.accepted.0 == "ack-0")
        );

        sim_clock.advance(CLOSED_PDATA_SHUTDOWN_GRACE);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("grace deadline should emit synthetic shutdown")
            .expect("synthetic shutdown should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == expected_deadline && reason == "pdata channel closed"
        ));
    }

    /// Scenario: more than `MAX_CONTROL_LOOKAHEAD` `TimerTick`s precede an
    /// explicit `Shutdown` when `pdata` is already closed and empty.
    /// Guarantees: the bounded scan loops across batches, drops every stale
    /// tick, and still latches the explicit `Shutdown` deadline.
    #[tokio::test]
    async fn exporter_inbox_scans_past_max_lookahead_ticks_on_pdata_close() {
        let (control_tx, control_rx) =
            mpsc::Channel::<NodeControlMsg<TestMsg>>::new(MAX_CONTROL_LOOKAHEAD + 16);
        let (pdata_tx, pdata_rx) = mpsc::Channel::<TestMsg>::new(16);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(control_rx)),
            Receiver::Local(LocalReceiver::mpsc(pdata_rx)),
            19,
            Interests::empty(),
        );

        let sim_clock = clock::SimClock::new();
        let _clock_guard = sim_clock.install();

        for _ in 0..(MAX_CONTROL_LOOKAHEAD + 5) {
            control_tx
                .send_async(NodeControlMsg::TimerTick {})
                .await
                .expect("tick should enqueue");
        }
        let requested_deadline = sim_clock.now() + Duration::from_millis(150);
        let requested_reason = "shutdown-past-lookahead";
        control_tx
            .send_async(NodeControlMsg::Shutdown {
                deadline: requested_deadline,
                reason: requested_reason.to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        drop(pdata_tx);

        let shutdown = tokio::time::timeout(Duration::from_millis(50), inbox.recv_when(true))
            .await
            .expect("shutdown beyond single scan batch should arrive")
            .expect("shutdown receive should succeed");
        assert!(matches!(
            shutdown,
            Message::Control(NodeControlMsg::Shutdown { deadline, ref reason })
                if deadline == requested_deadline && reason == requested_reason
        ));
    }
}
