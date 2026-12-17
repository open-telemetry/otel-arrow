// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Replays captures written by the OpenTelemetry Collector file exporter.
//!
//! A capture holds one OTLP JSON request per line, and every line is replayed as one batch.
//! Captures can be far larger than memory, so lines are read one at a time into a reusable buffer
//! and at most one decoded batch exists at any moment.

use super::config::{ProductionMode, TrafficConfig};
use super::producer::GenerateError;
use super::{TrafficGeneratorReceiver, fake_data, handle_control_msg, wait_for_terminal};
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::MessageSourceLocalEffectHandlerExtension;
use otel_arrow_dfe_engine::error::{Error, ReceiverErrorKind, TypedError};
use otel_arrow_dfe_engine::local::receiver as local;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_pdata::otlp::json::{JsonDecodeError, OtlpJsonMessage};
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{LogRecord, LogsData};
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    Exemplar, Metric, MetricsData, metric::Data,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::{Span, TracesData};
use otel_arrow_dfe_pdata_codec::OtapPayload;
use prost::EncodeError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::time::{Instant, sleep_until};

/// Selects the recorded files to replay.
///
/// Files must hold uncompressed, newline-delimited OTLP JSON, which is the file
/// exporter's default format. Each signal takes a list of paths or glob patterns.
/// A path without wildcards matches that one file, and `**` matches any number of
/// directories.
///
/// ```yaml
/// data_source:
///   file_replay:
///     logs: ["/captures/logs/**/*.json"]
///     metrics: ["/captures/metrics*.json"]
///     loop: true
/// ```
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileReplayConfig {
    /// Paths or globs for files containing logs.
    #[serde(default)]
    pub logs: Vec<String>,
    /// Paths or globs for files containing metrics.
    #[serde(default)]
    pub metrics: Vec<String>,
    /// Paths or globs for files containing traces.
    #[serde(default)]
    pub traces: Vec<String>,
    /// Whether to start over once all files of a signal have been replayed.
    /// By default everything is replayed once.
    #[serde(default, rename = "loop")]
    pub repeat: bool,
    /// Longest line to replay, in bytes, not counting the newline. Longer lines are skipped
    /// without being held in memory. The default matches the largest line that the file exporter
    /// of this engine writes by default.
    #[serde(default = "default_max_line_bytes")]
    pub max_line_bytes: usize,
}

const fn default_max_line_bytes() -> usize {
    64 * 1024 * 1024
}

impl Default for FileReplayConfig {
    fn default() -> Self {
        Self {
            logs: Vec::new(),
            metrics: Vec::new(),
            traces: Vec::new(),
            repeat: false,
            max_line_bytes: default_max_line_bytes(),
        }
    }
}

impl FileReplayConfig {
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.max_line_bytes == 0 {
            return Err("file_replay max_line_bytes must be at least 1".to_owned());
        }
        let mut globs = [&self.logs, &self.metrics, &self.traces]
            .into_iter()
            .flatten()
            .peekable();
        if globs.peek().is_none() {
            return Err(
                "file_replay requires at least one path or glob in logs, metrics, or traces"
                    .to_owned(),
            );
        }
        for pattern in globs {
            let _ = glob::Pattern::new(pattern)
                .map_err(|error| format!("invalid file_replay glob {pattern:?}: {error}"))?;
        }
        Ok(())
    }
}

impl TrafficGeneratorReceiver {
    /// Replays recorded batches until there are none left, then waits for shutdown.
    ///
    /// This loop is deliberately separate from `run_smooth` and `run_open`. Those work through one
    /// `TrafficRun` per second, which assumes that batches are interchangeable and that a second
    /// of traffic can be planned up front. Neither is true of a recording:
    ///
    /// - Batches must not be lost. When a run is late, the shared loops abandon what is left of it,
    ///   and `run_open` also drops a batch that the channel refused. Generated data can be
    ///   replaced by more of the same, but a recording would have gaps. Here, a batch that finds
    ///   the output channel full waits for room, and the next one is not read before it is sent.
    /// - The number of batches in a second is not known in advance. `run_smooth` needs it to space
    ///   batches evenly, but recorded batches vary in size, so finding it means decoding a second
    ///   of data ahead. That memory use grows with the rate, and the decoding would hold up the
    ///   thread at the start of every second. [`Pacer`] only needs the size of the next batch, so
    ///   one decoded batch is enough and decoding is spread out between sends.
    /// - Batches have a fixed size. `TrafficProducer` generates batches of the size it needs to
    ///   meet the rate and `max_signal_count`, while recorded batches are sent whole or not at all.
    ///
    /// The price is a second implementation of [`ProductionMode`]. Changes to its meaning, or to how
    /// the shared loops handle control messages and full channels, may be needed here too. The two
    /// already differ in that smooth mode spaces batches by item count here and evenly in
    /// `run_smooth`, in that this loop waits for room in a full channel where `run_open` retries
    /// right away, and in that this loop does not report the smooth metrics.
    pub(super) async fn run_file_replay(
        mut self: Box<Self>,
        mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        handler: &local::EffectHandler<OtapPdata>,
        mut replay: FileReplay,
    ) -> Result<TerminalState, Error> {
        /// What to do once any due time has passed.
        enum Next {
            Read,
            Send(Batch),
        }

        let enable_ack_nack = self.config.enable_ack_nack();
        let traffic_config = self.config.get_traffic_config();
        let rate = traffic_config
            .get_signal_rate()
            .and_then(|rate| NonZeroU64::new(rate as u64));
        let smooth = traffic_config.production_mode == ProductionMode::Smooth;

        let mut due = Instant::now();
        let mut pacer = Pacer::new(rate, smooth, due);
        let mut next = Next::Read;
        // A batch that found the output channel full, waiting for room. Nothing else is read until
        // it is sent. Dropping it drops the batch, so it is only dropped at shutdown.
        let mut sending: Option<PendingSend<'_>> = None;
        loop {
            tokio::select! {
                biased;

                msg = ctrl_msg_recv.recv() => {
                    if let Some(terminal) = handle_control_msg(
                        msg,
                        &mut ctrl_msg_recv,
                        handler,
                        enable_ack_nack,
                        &mut self.pending_completions,
                        &mut self.metrics,
                    ).await? {
                        return Ok(terminal);
                    }
                    continue;
                }

                result = finish_send(&mut sending), if sending.is_some() => {
                    sending = None;
                    result.map_err(|error| Error::ReceiverError {
                        receiver: handler.receiver_id(),
                        kind: ReceiverErrorKind::Other,
                        error: format!("Failed to send recorded data: {error}"),
                        source_detail: String::new(),
                    })?;
                    self.count_pending_completion();
                    continue;
                }

                _ = sleep_until(due), if sending.is_none() && due > Instant::now() => {}

                _ = std::future::ready(()), if sending.is_none() && due <= Instant::now() => {}
            }

            let sent = match next {
                Next::Read => {
                    let step = replay.step().await.map_err(|error| Error::ReceiverError {
                        receiver: handler.receiver_id(),
                        kind: ReceiverErrorKind::Other,
                        error: format!("Failed to replay recorded data: {error}"),
                        source_detail: String::new(),
                    })?;
                    next = match step {
                        Step::Batch(batch) => {
                            due = pacer.schedule(Instant::now(), batch.items());
                            Next::Send(batch)
                        }
                        Step::Skipped => {
                            // Nothing else in this loop waits while there is no batch to send.
                            tokio::task::yield_now().await;
                            Next::Read
                        }
                        Step::Finished => {
                            otel_info!("traffic_generator.file_replay.finished");
                            return wait_for_terminal(
                                ctrl_msg_recv,
                                handler,
                                enable_ack_nack,
                                &mut self.pending_completions,
                                &mut self.metrics,
                            )
                            .await;
                        }
                    };
                    continue;
                }
                Next::Send(batch) => {
                    let payload = batch
                        .into_payload(fake_data::current_time())
                        .map_err(GenerateError::from);
                    self.handle_payload(handler, payload)?
                }
            };
            next = Next::Read;
            if let Err(pdata) = sent {
                sending = Some(handler.send_message_with_source_node(pdata));
            }
        }
    }
}

/// Sending a batch once the output channel has room.
type PendingSend<'a> = Pin<Box<dyn Future<Output = Result<(), TypedError<OtapPdata>>> + 'a>>;

/// Completes when the pending send does, and never if there is none.
async fn finish_send(sending: &mut Option<PendingSend<'_>>) -> Result<(), TypedError<OtapPdata>> {
    match sending {
        Some(send) => send.await,
        None => std::future::pending().await,
    }
}

/// The period over which the rate is enforced.
const WINDOW: Duration = Duration::from_secs(1);

/// Assigns each batch a send time so that the average rate is the configured one.
///
/// Batches are never split, so the last batch of a one-second window can exceed the rate. The
/// excess is taken from the budget of the next window. A batch never uses more than one window of
/// budget, so at least one batch is sent per second, even if that exceeds the rate. Unused budget
/// is not carried over.
struct Pacer {
    /// Items per second, or `None` to send without pacing.
    rate: Option<NonZeroU64>,
    /// Whether to spread batches over the window instead of sending them at its start.
    smooth: bool,
    /// Start of the window that the next batch belongs to, which may be in the future.
    window_start: Instant,
    /// Budget already used in that window, in items. Always less than the rate.
    window_items: u64,
}

impl Pacer {
    const fn new(rate: Option<NonZeroU64>, smooth: bool, now: Instant) -> Self {
        Self {
            rate,
            smooth,
            window_start: now,
            window_items: 0,
        }
    }

    /// Reserves budget for a batch and returns when to send it, which may be in the past.
    ///
    /// Must be called exactly once per batch, in sending order.
    fn schedule(&mut self, now: Instant, items: u64) -> Instant {
        let Some(rate) = self.rate else {
            return now;
        };

        if now >= self.window_start + WINDOW {
            // Start afresh rather than catching up on windows missed during a stall.
            self.window_start = now;
            self.window_items = 0;
        }

        let due = match self.smooth {
            true => {
                self.window_start + WINDOW.mul_f64(self.window_items as f64 / rate.get() as f64)
            }
            false => self.window_start,
        };

        // Both terms are at most the rate, so this moves on by at most one window.
        self.window_items = self.window_items.saturating_add(items.min(rate.get()));
        if self.window_items >= rate.get() {
            self.window_start += WINDOW;
            self.window_items -= rate.get();
        }
        debug_assert!(self.window_items < rate.get());
        due
    }
}

/// One recorded request, with its original timestamps.
struct Batch {
    message: OtlpProtoMessage,
    items: u64,
}

impl Batch {
    /// The number of log records, data points, or spans in the batch.
    const fn items(&self) -> u64 {
        self.items
    }

    /// Moves the recorded timestamps to `now_unix_nano` and encodes the batch.
    fn into_payload(mut self, now_unix_nano: u64) -> Result<OtapPayload, EncodeError> {
        rebase_timestamps(&mut self.message, now_unix_nano);
        self.message.try_into()
    }
}

/// The outcome of one bounded unit of replay work.
enum Step {
    /// A batch is ready to be sent.
    Batch(Batch),
    /// No batch yet. The caller should step again after handling other work.
    Skipped,
    /// There is nothing left to replay.
    Finished,
}

/// Replays the configured signals, which take turns producing one batch each.
pub(super) struct FileReplay {
    streams: Vec<SignalStream>,
    /// Index in `streams` of the signal whose turn it is.
    turn: usize,
    /// Items that may still be produced, when `max_signal_count` is set.
    remaining_items: Option<u64>,
}

impl FileReplay {
    /// Finds the files to replay. File contents are only read by [`Self::step`].
    pub(super) fn new(config: &FileReplayConfig, traffic: &TrafficConfig) -> Result<Self, String> {
        let signals = [
            (SignalType::Logs, &config.logs),
            (SignalType::Metrics, &config.metrics),
            (SignalType::Traces, &config.traces),
        ];
        let mut streams = Vec::with_capacity(signals.len());
        for (signal, globs) in signals {
            if globs.is_empty() {
                continue;
            }
            let files = find_files(globs)?;
            if files.is_empty() {
                return Err(format!(
                    "file_replay found no files for {signal:?} matching {globs:?}"
                ));
            }
            streams.push(SignalStream::new(
                signal,
                files,
                config.repeat,
                config.max_line_bytes,
            ));
        }
        Ok(Self {
            streams,
            turn: 0,
            remaining_items: traffic.get_max_signal_count(),
        })
    }

    /// Reads at most one line of the signal whose turn it is.
    async fn step(&mut self) -> io::Result<Step> {
        let Some(stream) = self.streams.get_mut(self.turn) else {
            return Ok(Step::Finished);
        };
        match stream.step().await? {
            Step::Batch(batch) => {
                if let Some(remaining) = &mut self.remaining_items {
                    let Some(left) = remaining.checked_sub(batch.items) else {
                        self.streams.clear();
                        return Ok(Step::Finished);
                    };
                    *remaining = left;
                }
                self.turn = (self.turn + 1) % self.streams.len();
                Ok(Step::Batch(batch))
            }
            Step::Skipped => Ok(Step::Skipped),
            Step::Finished => {
                let _ = self.streams.remove(self.turn);
                if self.turn == self.streams.len() {
                    self.turn = 0;
                }
                Ok(Step::Skipped)
            }
        }
    }
}

/// Replays the files of one signal in order.
struct SignalStream {
    signal: SignalType,
    files: Vec<PathBuf>,
    /// Index in `files` of the next file to open.
    next_file: usize,
    current: Option<LineReader<BufReader<File>>>,
    /// Holds the line being decoded. Reused for every line of every file.
    line: Vec<u8>,
    max_line_bytes: usize,
    repeat: bool,
    /// Whether the current pass over `files` has produced a batch.
    pass_has_batch: bool,
    /// Whether this is the first pass, the only one that reports bad lines.
    first_pass: bool,
}

impl SignalStream {
    const fn new(
        signal: SignalType,
        files: Vec<PathBuf>,
        repeat: bool,
        max_line_bytes: usize,
    ) -> Self {
        Self {
            signal,
            files,
            next_file: 0,
            current: None,
            line: Vec::new(),
            max_line_bytes,
            repeat,
            pass_has_batch: false,
            first_pass: true,
        }
    }

    async fn step(&mut self) -> io::Result<Step> {
        let Some(reader) = &mut self.current else {
            return self.open_next_file().await;
        };
        match reader.read_line(self.signal, &mut self.line).await? {
            Line::Batch(batch) => {
                self.pass_has_batch = true;
                Ok(Step::Batch(batch))
            }
            Line::Skipped => Ok(Step::Skipped),
            Line::EndOfFile => {
                if self.first_pass {
                    reader.report_bad_lines();
                }
                self.current = None;
                Ok(Step::Skipped)
            }
        }
    }

    async fn open_next_file(&mut self) -> io::Result<Step> {
        if let Some(path) = self.files.get(self.next_file) {
            self.next_file += 1;
            let file = File::open(path)
                .await
                .map_err(|error| with_path(path, error))?;
            let reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
            self.current = Some(LineReader::new(path.clone(), reader, self.max_line_bytes));
            return Ok(Step::Skipped);
        }

        if !self.pass_has_batch {
            otel_warn!(
                "traffic_generator.file_replay.no_batches",
                signal = signal_name(self.signal),
                message = "None of the matched files contain usable data for this signal"
            );
            return Ok(Step::Finished);
        }
        if !self.repeat {
            return Ok(Step::Finished);
        }
        self.next_file = 0;
        self.pass_has_batch = false;
        self.first_pass = false;
        Ok(Step::Skipped)
    }
}

/// The value of the `signal` attribute in internal telemetry.
const fn signal_name(signal: SignalType) -> &'static str {
    match signal {
        SignalType::Logs => "logs",
        SignalType::Metrics => "metrics",
        SignalType::Traces => "traces",
    }
}

/// The outcome of one call to [`LineReader::read_line`].
enum Line {
    Batch(Batch),
    /// No batch, because the line is unusable or not complete yet.
    Skipped,
    EndOfFile,
}

/// How much of a file is read at a time.
const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Reads batches from one file, keeping track of lines that cannot be decoded.
struct LineReader<R> {
    path: PathBuf,
    reader: R,
    max_line_bytes: usize,
    /// The length so far of a line that continues past the bytes read, which are in the caller's
    /// line buffer if the line still fits.
    partial_line: Option<usize>,
    line_number: u64,
    bad_lines: u64,
    first_bad_line: Option<(u64, BadLine)>,
}

impl<R: AsyncBufRead + Unpin> LineReader<R> {
    const fn new(path: PathBuf, reader: R, max_line_bytes: usize) -> Self {
        Self {
            path,
            reader,
            max_line_bytes,
            partial_line: None,
            line_number: 0,
            bad_lines: 0,
            first_bad_line: None,
        }
    }

    /// Reads at most one read buffer, and decodes the line in `line` once it is complete. A line
    /// longer than the read buffer takes several calls, which must all pass the same `line`.
    async fn read_line(&mut self, signal: SignalType, line: &mut Vec<u8>) -> io::Result<Line> {
        let length = match self
            .read_chunk(line)
            .await
            .map_err(|error| with_path(&self.path, error))?
        {
            Chunk::Line(length) => length,
            Chunk::Partial => return Ok(Line::Skipped),
            Chunk::EndOfFile => return Ok(Line::EndOfFile),
        };
        self.line_number += 1;
        if length > self.max_line_bytes {
            self.record_bad_line(BadLine::TooLong {
                length,
                max: self.max_line_bytes,
            });
            return Ok(Line::Skipped);
        }
        if line.trim_ascii().is_empty() {
            return Ok(Line::Skipped);
        }

        let message = match OtlpJsonMessage::from_slice(signal, line) {
            Ok(json) => OtlpProtoMessage::from(json),
            Err(error) => {
                self.record_bad_line(BadLine::Malformed(error));
                return Ok(Line::Skipped);
            }
        };
        // The Collector can write several signals to one file, so lines of other signals, which
        // decode to empty messages, are expected.
        let items = message.num_items() as u64;
        if items == 0 {
            return Ok(Line::Skipped);
        }
        Ok(Line::Batch(Batch { message, items }))
    }

    /// Reads up to the next newline, or to the end of the read buffer if that comes first. A line
    /// is kept in `line` only while it fits in `max_line_bytes`, so a longer one is never held in
    /// memory and leaves `line` empty.
    async fn read_chunk(&mut self, line: &mut Vec<u8>) -> io::Result<Chunk> {
        let started = self.partial_line.is_some();
        let mut length = self.partial_line.take().unwrap_or_else(|| {
            line.clear();
            0
        });
        let available = self.reader.fill_buf().await?;
        if available.is_empty() {
            // A last line without a newline ends with the file.
            return Ok(match started {
                true => Chunk::Line(length),
                false => Chunk::EndOfFile,
            });
        }

        let newline = available.iter().position(|&byte| byte == b'\n');
        let part = &available[..newline.unwrap_or(available.len())];
        length += part.len();
        if length <= self.max_line_bytes {
            line.extend_from_slice(part);
        } else {
            line.clear();
        }
        let consumed = newline.map_or(part.len(), |newline| newline + 1);
        self.reader.consume(consumed);
        debug_assert!(line.len() <= self.max_line_bytes);
        if newline.is_none() {
            self.partial_line = Some(length);
            return Ok(Chunk::Partial);
        }
        Ok(Chunk::Line(length))
    }

    fn record_bad_line(&mut self, bad_line: BadLine) {
        self.bad_lines += 1;
        if self.first_bad_line.is_none() {
            self.first_bad_line = Some((self.line_number, bad_line));
        }
    }

    fn report_bad_lines(&self) {
        let Some((first_line, error)) = &self.first_bad_line else {
            return;
        };
        otel_warn!(
            "traffic_generator.file_replay.lines_skipped",
            path = %self.path.display(),
            skipped = self.bad_lines,
            first_line,
            error = %error,
            message = "Skipped lines that are not valid OTLP JSON or exceed max_line_bytes"
        );
    }
}

/// The outcome of reading one chunk of a file.
enum Chunk {
    /// A line is complete. Holds its length without the newline.
    Line(usize),
    /// The line continues past the bytes read so far.
    Partial,
    EndOfFile,
}

/// Why a line could not be replayed.
enum BadLine {
    Malformed(JsonDecodeError),
    TooLong { length: usize, max: usize },
}

impl fmt::Display for BadLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(error) => error.fmt(f),
            Self::TooLong { length, max } => {
                write!(f, "line of {length} bytes exceeds max_line_bytes of {max}")
            }
        }
    }
}

fn with_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// Shape of the rotation timestamp in file names, where `0` stands for any digit.
const TIMESTAMP_SHAPE: &[u8] = b"0000-00-00T00-00-00.000";

/// Returns the files matching any of `globs`, oldest first and without duplicates.
///
/// Files are ordered by rotation timestamp, then path. The Collector renames a file when it
/// rotates, so a file without a timestamp is the one it was still writing to and sorts last.
fn find_files(globs: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut paths = BTreeSet::new();
    for pattern in globs {
        let matches = glob::glob(pattern).map_err(|error| format!("glob {pattern:?}: {error}"))?;
        for path in matches {
            let path = path.map_err(|error| format!("glob {pattern:?}: {error}"))?;
            if path.is_file() {
                let _ = paths.insert(path);
            }
        }
    }

    let mut files: Vec<PathBuf> = paths.into_iter().collect();
    // The sort is stable, so files with equal keys stay in path order.
    files.sort_by_cached_key(|path| {
        let timestamp = rotation_timestamp(path);
        (timestamp.is_none(), timestamp)
    });
    Ok(files)
}

/// Extracts the timestamp that rotation adds to file names, such as
/// `data-2022-09-14T05-02-14.173-size.json`. Older Collector versions omit the `-size` reason.
///
/// The fixed-width format means that timestamps order correctly as strings.
fn rotation_timestamp(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    let matches_shape = |candidate: &[u8]| {
        candidate
            .iter()
            .zip(TIMESTAMP_SHAPE)
            .all(|(byte, shape)| match shape {
                b'0' => byte.is_ascii_digit(),
                _ => byte == shape,
            })
    };
    // Rotation adds the timestamp at the end of the name, so prefer the last match.
    let timestamp = name
        .as_bytes()
        .windows(TIMESTAMP_SHAPE.len() + 1)
        .rev()
        .find(|window| window[0] == b'-' && matches_shape(&window[1..]))?;
    Some(String::from_utf8_lossy(&timestamp[1..]).into_owned())
}

/// Shifts every timestamp in `message` so that its first record happens at `now_unix_nano`.
///
/// A timestamp of zero means "not set" in OTLP and is left alone. A message without any record
/// timestamp is unchanged.
fn rebase_timestamps(message: &mut OtlpProtoMessage, now_unix_nano: u64) {
    match message {
        OtlpProtoMessage::Logs(logs) => rebase_logs(logs, now_unix_nano),
        OtlpProtoMessage::Metrics(metrics) => rebase_metrics(metrics, now_unix_nano),
        OtlpProtoMessage::Traces(traces) => rebase_traces(traces, now_unix_nano),
    }
}

fn rebase_logs(logs: &mut LogsData, now_unix_nano: u64) {
    let epoch = logs
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
        .find_map(log_time);
    let Some(shift) = Shift::new(epoch, now_unix_nano) else {
        return;
    };

    let records = logs
        .resource_logs
        .iter_mut()
        .flat_map(|resource| &mut resource.scope_logs)
        .flat_map(|scope| &mut scope.log_records);
    for record in records {
        shift.apply(&mut record.time_unix_nano);
        shift.apply(&mut record.observed_time_unix_nano);
    }
}

fn log_time(record: &LogRecord) -> Option<u64> {
    first_set([record.time_unix_nano, record.observed_time_unix_nano])
}

fn rebase_metrics(metrics: &mut MetricsData, now_unix_nano: u64) {
    let epoch = metrics
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics)
        .find_map(metric_time);
    let Some(shift) = Shift::new(epoch, now_unix_nano) else {
        return;
    };

    let data = metrics
        .resource_metrics
        .iter_mut()
        .flat_map(|resource| &mut resource.scope_metrics)
        .flat_map(|scope| &mut scope.metrics)
        .filter_map(|metric| metric.data.as_mut());
    for data in data {
        shift_data(data, &shift);
    }
}

fn metric_time(metric: &Metric) -> Option<u64> {
    macro_rules! first_point_time {
        ($data:expr) => {
            $data
                .data_points
                .iter()
                .find_map(|point| first_set([point.time_unix_nano, point.start_time_unix_nano]))
        };
    }
    match metric.data.as_ref()? {
        Data::Gauge(gauge) => first_point_time!(gauge),
        Data::Sum(sum) => first_point_time!(sum),
        Data::Histogram(histogram) => first_point_time!(histogram),
        Data::ExponentialHistogram(histogram) => first_point_time!(histogram),
        Data::Summary(summary) => first_point_time!(summary),
    }
}

fn shift_data(data: &mut Data, shift: &Shift) {
    macro_rules! shift_points {
        ($data:expr) => {
            for point in &mut $data.data_points {
                shift.apply(&mut point.start_time_unix_nano);
                shift.apply(&mut point.time_unix_nano);
                shift_exemplars(&mut point.exemplars, shift);
            }
        };
    }
    match data {
        Data::Gauge(gauge) => shift_points!(gauge),
        Data::Sum(sum) => shift_points!(sum),
        Data::Histogram(histogram) => shift_points!(histogram),
        Data::ExponentialHistogram(histogram) => shift_points!(histogram),
        Data::Summary(summary) => {
            for point in &mut summary.data_points {
                shift.apply(&mut point.start_time_unix_nano);
                shift.apply(&mut point.time_unix_nano);
            }
        }
    }
}

fn shift_exemplars(exemplars: &mut [Exemplar], shift: &Shift) {
    for exemplar in exemplars {
        shift.apply(&mut exemplar.time_unix_nano);
    }
}

fn rebase_traces(traces: &mut TracesData, now_unix_nano: u64) {
    let epoch = traces
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .flat_map(|scope| &scope.spans)
        .find_map(span_time);
    let Some(shift) = Shift::new(epoch, now_unix_nano) else {
        return;
    };

    let spans = traces
        .resource_spans
        .iter_mut()
        .flat_map(|resource| &mut resource.scope_spans)
        .flat_map(|scope| &mut scope.spans);
    for span in spans {
        shift.apply(&mut span.start_time_unix_nano);
        shift.apply(&mut span.end_time_unix_nano);
        for event in &mut span.events {
            shift.apply(&mut event.time_unix_nano);
        }
    }
}

fn span_time(span: &Span) -> Option<u64> {
    first_set([span.start_time_unix_nano, span.end_time_unix_nano])
}

/// Returns the first timestamp that is set, meaning not zero.
fn first_set(times: [u64; 2]) -> Option<u64> {
    times.into_iter().find(|time| *time != 0)
}

/// The distance between the recorded epoch and the replay epoch.
struct Shift {
    epoch: u64,
    now: u64,
}

impl Shift {
    fn new(epoch: Option<u64>, now: u64) -> Option<Self> {
        epoch.map(|epoch| Self { epoch, now })
    }

    fn apply(&self, time: &mut u64) {
        if *time == 0 {
            return;
        }
        // Records can be out of order, so the offset from the epoch may be negative.
        *time = match time.checked_sub(self.epoch) {
            Some(after) => self.now.saturating_add(after),
            None => self.now.saturating_sub(self.epoch - *time),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::{Config, DataSource};
    use super::super::tests::traffic_receiver;
    use super::super::{TRAFFIC_GENERATOR_RECEIVER_URN, validate_config_impl};
    use super::*;
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_engine::config::ReceiverConfig;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::NodeControlMsg;
    use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
    use otel_arrow_dfe_engine::testing::{receiver::TestRuntime, test_node};
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{ResourceLogs, ScopeLogs};
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram, HistogramDataPoint,
        NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum, Summary, SummaryDataPoint,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::{ResourceSpans, ScopeSpans, span};
    use otel_arrow_dfe_pdata::{OtlpProtoBytes, TryIntoWithOptions};
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use prost::Message;
    use serde_json::{Value, json};
    use std::cell::Cell;
    use std::fmt::Write as _;
    use std::fs;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Instant as StdInstant;
    use tempfile::TempDir;
    use tokio::io::{AsyncRead, ReadBuf};

    // Configuration

    fn file_replay_config(
        file_replay: Value,
        traffic_config: Value,
    ) -> Result<Config, serde_json::Error> {
        serde_json::from_value(json!({
            "data_source": { "file_replay": file_replay },
            "traffic_config": traffic_config,
        }))
    }

    /// Scenario: A file replay source sets globs, `loop`, and settings it does not use, including
    /// zero weights and either generation strategy.
    /// Guarantees: The globs and loop setting are parsed and the unused settings are accepted.
    #[test]
    fn file_replay_ignores_settings_for_generated_data() {
        for strategy in ["fresh", "pre_generated"] {
            let config: Config = serde_json::from_value(json!({
                "data_source": { "file_replay": { "logs": ["a/**/*.json", "b"], "loop": true } },
                "generation_strategy": strategy,
                "traffic_config": { "max_batch_size": 0 },
            }))
            .expect("config should parse");
            config.validate().expect("config should be valid");
            assert_eq!(
                config.data_source(),
                &DataSource::FileReplay(FileReplayConfig {
                    logs: vec!["a/**/*.json".to_owned(), "b".to_owned()],
                    repeat: true,
                    ..Default::default()
                })
            );
        }
    }

    /// Scenario: Neither `loop` nor `max_line_bytes` is configured.
    /// Guarantees: The recording is replayed once, and lines of up to 64 MiB are replayed.
    #[test]
    fn file_replay_defaults() {
        let config = file_replay_config(json!({ "traces": ["t"] }), json!({})).expect("parses");
        let DataSource::FileReplay(file_replay) = config.data_source() else {
            panic!("expected file_replay, got {:?}", config.data_source());
        };
        assert!(!file_replay.repeat);
        assert_eq!(file_replay.max_line_bytes, 64 * 1024 * 1024);
    }

    /// Scenario: A file replay source has no paths, a malformed glob, a line limit of zero, or a
    /// rate of zero.
    /// Guarantees: Each is rejected with an error naming the problem.
    #[test]
    fn file_replay_rejects_invalid_settings() {
        let cases = [
            (json!({}), json!({}), "at least one path"),
            (
                json!({ "logs": [], "loop": true }),
                json!({}),
                "at least one path",
            ),
            (
                json!({ "logs": ["ok"], "metrics": ["a/***"] }),
                json!({}),
                "a/***",
            ),
            (
                json!({ "logs": ["ok"], "max_line_bytes": 0 }),
                json!({}),
                "max_line_bytes",
            ),
            (
                json!({ "logs": ["ok"] }),
                json!({ "signals_per_second": 0 }),
                "signals_per_second",
            ),
        ];
        for (file_replay, traffic_config, expected) in cases {
            let error = file_replay_config(file_replay, traffic_config)
                .expect("config should parse")
                .validate()
                .expect_err("config should be rejected")
                .to_string();
            assert!(error.contains(expected), "{error:?} lacks {expected:?}");
        }
        assert!(file_replay_config(json!({ "log": ["typo"] }), json!({})).is_err());
    }

    // Receiver

    /// Runs a file replay of `lines` on paused time and receives `expected` batches. Unless
    /// `file_replay` enables `loop`, it then checks that no other batch arrives before the
    /// receiver has nothing left to do. Returns the first log record of every batch with the time
    /// it arrived.
    ///
    /// With paused time, Tokio moves the clock forward only while every task waits, so a timeout
    /// expires only once the receiver is idle, and rate limits take no real time.
    fn replay_logs(
        lines: &[String],
        file_replay: Value,
        signals_per_second: Option<usize>,
        expected: usize,
    ) -> Vec<(Instant, LogRecord)> {
        let root = TempDir::new().expect("creates directory");
        fs::write(root.path().join("logs.json"), lines.join("\n")).expect("writes file");
        let repeat = file_replay["loop"] == json!(true);
        let mut file_replay = file_replay;
        file_replay["logs"] = json!([format!("{}/*.json", root.path().display())]);
        let config = validate_config_impl(&json!({
            "data_source": { "file_replay": file_replay },
            "traffic_config": { "signals_per_second": signals_per_second },
        }))
        .expect("valid config");

        TestRuntime::new()
            .set_receiver(file_replay_receiver(config))
            .run_test(|_| async { tokio::time::pause() })
            .run_validation_concurrent(move |mut ctx| async move {
                let mut received = Vec::with_capacity(expected);
                while received.len() < expected {
                    let pdata = tokio::time::timeout(Duration::from_secs(60), ctx.recv())
                        .await
                        .expect("receiver sends the next batch")
                        .expect("receiver is still running");
                    received.push((Instant::now(), first_log_record(pdata)));
                    // Let the receiver run into the full channel before making room.
                    tokio::task::yield_now().await;
                }
                if !repeat {
                    let extra = tokio::time::timeout(Duration::from_secs(60), ctx.recv()).await;
                    assert!(extra.is_err(), "received more batches than were recorded");
                }
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now(),
                    reason: "test".to_owned(),
                })
                .await
                .expect("receiver is still running");
                drop(root);
                received
            })
    }

    fn first_log_record(pdata: OtapPdata) -> LogRecord {
        let Ok(OtlpProtoBytes::ExportLogsRequest(bytes)) = pdata.payload().try_into_with_default()
        else {
            panic!("expected logs");
        };
        let logs = LogsData::decode(bytes.as_ref()).expect("can decode bytes");
        logs.resource_logs[0].scope_logs[0].log_records[0].clone()
    }

    /// Wraps a receiver whose output channel has a single slot, so that it runs into a full
    /// channel on nearly every batch.
    fn file_replay_receiver(config: Config) -> ReceiverWrapper<OtapPdata> {
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("traffic_generator_file_replay"),
            Arc::new(NodeUserConfig::new_receiver_config(
                TRAFFIC_GENERATOR_RECEIVER_URN,
            )),
            &ReceiverConfig::with_channel_capacities("file_replay", 10, 1),
        )
    }

    /// A recorded request with one log record, whose event name is `name`.
    fn recorded_log(name: usize) -> String {
        format!(
            r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{"timeUnixNano":"1000","observedTimeUnixNano":"1500","eventName":"{name}"}}]}}]}}]}}"#
        )
    }

    fn event_names(received: &[(Instant, LogRecord)]) -> Vec<&str> {
        received
            .iter()
            .map(|(_, record)| record.event_name.as_str())
            .collect()
    }

    /// Scenario: A recording is replayed once, without a rate, into a channel with a single slot.
    /// Guarantees: Every batch arrives exactly once and in order, with timestamps moved to the
    /// time of sending, and the receiver then idles until shutdown.
    #[test]
    fn receiver_survives_backpressure() {
        const BATCHES: usize = 200;
        let lines: Vec<_> = (0..BATCHES).map(recorded_log).collect();
        let before = fake_data::current_time();
        let received = replay_logs(&lines, json!({}), None, BATCHES);

        let expected: Vec<_> = (0..BATCHES).map(|name| name.to_string()).collect();
        assert_eq!(event_names(&received), expected);
        for (_, record) in &received {
            assert!((before..=fake_data::current_time()).contains(&record.time_unix_nano));
            assert_eq!(record.observed_time_unix_nano, record.time_unix_nano + 500);
        }
    }

    /// Scenario: The output channel stays full while the receiver holds a batch that it cannot
    /// send yet.
    /// Guarantees: The receiver waits for room without running in the meantime, and no batch is
    /// lost.
    #[test]
    fn receiver_waits_for_room_in_a_full_channel() {
        const BATCHES: usize = 3;
        let root = TempDir::new().expect("creates directory");
        let path = root.path().join("logs.json");
        let lines: Vec<_> = (0..BATCHES).map(recorded_log).collect();
        fs::write(&path, lines.join("\n")).expect("writes file");
        let config = validate_config_impl(&json!({
            "data_source": { "file_replay": { "logs": [path] } },
            "traffic_config": {},
        }))
        .expect("valid config");

        TestRuntime::new()
            .set_receiver(file_replay_receiver(config))
            .run_test(|_| async { tokio::time::pause() })
            .run_validation_concurrent(move |mut ctx| async move {
                // On paused time, the clock only moves on once every task waits, and not while a
                // file read is in progress. With no rate, the receiver can only wait while it
                // holds a batch that does not fit in the channel's only slot. A receiver that
                // kept retrying would keep this sleep from ever ending.
                tokio::time::sleep(Duration::from_secs(3600)).await;

                let mut names = Vec::with_capacity(BATCHES);
                for _ in 0..BATCHES {
                    let pdata = ctx.recv().await.expect("receiver is still running");
                    names.push(first_log_record(pdata).event_name);
                }
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now(),
                    reason: "test".to_owned(),
                })
                .await
                .expect("receiver is still running");
                drop(root);
                assert_eq!(names, ["0", "1", "2"]);
            });
    }

    /// Scenario: A two-line recording is replayed with `loop` enabled.
    /// Guarantees: The recording repeats in order, and the receiver still obeys shutdown.
    #[test]
    fn receiver_loops_until_shutdown() {
        let lines = [recorded_log(0), recorded_log(1)];
        let received = replay_logs(&lines, json!({ "loop": true }), None, 5);
        assert_eq!(event_names(&received), ["0", "1", "0", "1", "0"]);
    }

    /// Scenario: Shutdown is requested by another task on the same thread while the receiver is
    /// working through a long stretch of lines without usable data.
    /// Guarantees: The receiver lets that task run and stops before reaching the batch at the end.
    #[test]
    fn receiver_skipping_lines_does_not_block_shutdown() {
        let root = TempDir::new().expect("creates directory");
        let path = root.path().join("logs.json");
        fs::write(&path, "\n".repeat(10_000) + &recorded_log(0)).expect("writes file");
        let config = validate_config_impl(&json!({
            "data_source": { "file_replay": { "logs": [path] } },
            "traffic_config": {},
        }))
        .expect("valid config");

        TestRuntime::new()
            .set_receiver(file_replay_receiver(config))
            .run_test(|ctx| async move {
                ctx.send_shutdown(StdInstant::now(), "test")
                    .await
                    .expect("receiver is still running");
            })
            .run_validation(|mut ctx| async move {
                // The receiver has stopped, so this returns at once.
                let received = ctx.recv().await;
                assert!(received.is_err(), "replay ran to the end");
            });
    }

    /// Scenario: Two single-record batches are replayed at one record per second.
    /// Guarantees: The second batch is held back until the next one-second window.
    #[test]
    fn receiver_respects_the_rate() {
        let lines = [recorded_log(0), recorded_log(1)];
        let received = replay_logs(&lines, json!({}), Some(1), 2);
        assert_eq!(event_names(&received), ["0", "1"]);
        // The window starts when the receiver does, shortly before the clock is paused, and
        // timers fire on whole milliseconds.
        let gap = received[1].0 - received[0].0;
        assert!(
            gap > Duration::from_millis(900) && gap < Duration::from_millis(1100),
            "{gap:?}"
        );
    }

    // Reading and ordering batches

    /// A line holding `count` log records whose severity text is `name`.
    fn logs_line(name: &str, count: usize) -> String {
        let records = vec![format!(r#"{{"timeUnixNano":"1","severityText":"{name}"}}"#); count];
        format!(
            r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{}]}}]}}]}}"#,
            records.join(",")
        )
    }

    /// A line holding one span called `name`.
    fn spans_line(name: &str) -> String {
        format!(r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"name":"{name}"}}]}}]}}]}}"#)
    }

    /// The name given to the batch by [`logs_line`] or [`spans_line`].
    fn batch_name(batch: &Batch) -> String {
        match &batch.message {
            OtlpProtoMessage::Logs(logs) => logs.resource_logs[0].scope_logs[0].log_records[0]
                .severity_text
                .clone(),
            OtlpProtoMessage::Traces(traces) => traces.resource_spans[0].scope_spans[0].spans[0]
                .name
                .clone(),
            OtlpProtoMessage::Metrics(_) => panic!("unexpected metrics"),
        }
    }

    fn write(root: &TempDir, name: &str, lines: &[String]) -> String {
        let path = root.path().join(name);
        fs::write(&path, lines.join("\n")).expect("writes file");
        path.display().to_string()
    }

    fn replay(config: FileReplayConfig, max_signal_count: Option<u64>) -> FileReplay {
        let traffic = TrafficConfig::new(None, max_signal_count, 1, 0, 0, 0);
        FileReplay::new(&config, &traffic).expect("finds files")
    }

    /// Steps until `limit` batches were produced or replay finished, and returns the batch names.
    async fn batch_names(replay: &mut FileReplay, limit: usize) -> Vec<String> {
        let mut names = Vec::new();
        while names.len() < limit {
            match replay.step().await.expect("reads files") {
                Step::Batch(batch) => names.push(batch_name(&batch)),
                Step::Skipped => {}
                Step::Finished => break,
            }
        }
        names
    }

    /// Scenario: A rotated capture is replayed once, and the last line has no newline.
    /// Guarantees: Every line becomes one batch, in file and line order, and replay then stays
    /// finished.
    #[tokio::test]
    async fn replays_every_line_once_in_order() {
        let root = TempDir::new().expect("creates directory");
        let _ = write(&root, "logs.json", &[logs_line("c", 1)]);
        let _ = write(
            &root,
            "logs-2022-01-01T00-00-00.000-size.json",
            &[logs_line("a", 3), logs_line("b", 1)],
        );

        let config = FileReplayConfig {
            logs: vec![format!("{}/*.json", root.path().display())],
            ..Default::default()
        };
        let mut replay = replay(config, None);
        assert_eq!(batch_names(&mut replay, usize::MAX).await, ["a", "b", "c"]);
        assert!(matches!(replay.step().await, Ok(Step::Finished)));
    }

    /// Scenario: Two signals with different numbers of batches are replayed once.
    /// Guarantees: They alternate until one runs out, after which the other continues alone.
    #[tokio::test]
    async fn signals_take_turns() {
        let root = TempDir::new().expect("creates directory");
        let config = FileReplayConfig {
            logs: vec![write(
                &root,
                "logs.json",
                &[
                    logs_line("log1", 1),
                    logs_line("log2", 1),
                    logs_line("log3", 1),
                ],
            )],
            traces: vec![write(&root, "traces.json", &[spans_line("span1")])],
            ..Default::default()
        };
        assert_eq!(
            batch_names(&mut replay(config, None), usize::MAX).await,
            ["log1", "span1", "log2", "log3"]
        );
    }

    /// Scenario: Looping is enabled for signals with different numbers of batches.
    /// Guarantees: Each signal starts over by itself, in the original order.
    #[tokio::test]
    async fn loops_each_signal_independently() {
        let root = TempDir::new().expect("creates directory");
        let config = FileReplayConfig {
            logs: vec![write(
                &root,
                "logs.json",
                &[logs_line("log1", 1), logs_line("log2", 1)],
            )],
            traces: vec![write(&root, "traces.json", &[spans_line("span1")])],
            repeat: true,
            ..Default::default()
        };
        assert_eq!(
            batch_names(&mut replay(config, None), 6).await,
            ["log1", "span1", "log2", "span1", "log1", "span1"]
        );
    }

    /// Scenario: One file mixes signals, blank lines, malformed JSON, and a truncated last line.
    /// Guarantees: Each signal replays exactly its own usable lines.
    #[tokio::test]
    async fn skips_lines_without_usable_data() {
        let root = TempDir::new().expect("creates directory");
        let truncated = logs_line("truncated", 1)[..40].to_owned();
        let path = write(
            &root,
            "mixed.json",
            &[
                spans_line("span1"),
                logs_line("log1", 1),
                String::new(),
                "not json".to_owned(),
                logs_line("log2", 1),
                truncated,
            ],
        );
        let config = FileReplayConfig {
            logs: vec![path.clone()],
            traces: vec![path],
            ..Default::default()
        };
        assert_eq!(
            batch_names(&mut replay(config, None), usize::MAX).await,
            ["log1", "span1", "log2"]
        );
    }

    /// Scenario: Looping is enabled but no line contains data for the signal.
    /// Guarantees: Replay finishes instead of reading the files forever.
    #[tokio::test]
    async fn looping_stops_without_usable_data() {
        let root = TempDir::new().expect("creates directory");
        let config = FileReplayConfig {
            logs: vec![write(&root, "spans.json", &[spans_line("span1")])],
            repeat: true,
            ..Default::default()
        };
        let mut replay = replay(config, None);
        let mut finished = false;
        for _ in 0..20 {
            finished |= matches!(replay.step().await, Ok(Step::Finished));
        }
        assert!(finished);
    }

    /// Scenario: `max_signal_count` is reached exactly, or falls inside a batch.
    /// Guarantees: Batches are sent whole, the limit is never exceeded, and replay then stops even
    /// when a later batch would fit.
    #[tokio::test]
    async fn stops_before_exceeding_max_signal_count() {
        let root = TempDir::new().expect("creates directory");
        let lines = [logs_line("a", 3), logs_line("b", 3), logs_line("c", 1)];
        let path = write(&root, "logs.json", &lines);
        for (limit, expected) in [(6, vec!["a", "b"]), (5, vec!["a"]), (2, vec![])] {
            let config = FileReplayConfig {
                logs: vec![path.clone()],
                repeat: true,
                ..Default::default()
            };
            let mut replay = replay(config, Some(limit));
            assert_eq!(
                batch_names(&mut replay, 100).await,
                expected,
                "limit {limit}"
            );
        }
    }

    /// Scenario: One of two configured signals has globs that match nothing.
    /// Guarantees: Construction fails and names the signal and its globs.
    #[test]
    fn reports_signals_without_files() {
        let root = TempDir::new().expect("creates directory");
        let config = FileReplayConfig {
            logs: vec![write(&root, "logs.json", &[logs_line("a", 1)])],
            metrics: vec![format!("{}/nothing*", root.path().display())],
            ..Default::default()
        };
        let traffic = TrafficConfig::new(None, None, 1, 0, 0, 0);
        let Err(error) = FileReplay::new(&config, &traffic) else {
            panic!("expected an error");
        };
        assert!(
            error.contains("Metrics") && error.contains("nothing*"),
            "{error}"
        );
    }

    /// Scenario: A file disappears between discovery and replay.
    /// Guarantees: The error names the file.
    #[tokio::test]
    async fn reports_unreadable_files() {
        let root = TempDir::new().expect("creates directory");
        let path = write(&root, "logs.json", &[logs_line("a", 1)]);
        let config = FileReplayConfig {
            logs: vec![path.clone()],
            ..Default::default()
        };
        let mut replay = replay(config, None);
        fs::remove_file(&path).expect("removes file");
        let Err(error) = replay.step().await else {
            panic!("expected an error");
        };
        assert!(error.to_string().contains("logs.json"), "{error}");
    }

    /// Counts the bytes read from `inner`.
    struct CountingReader<R> {
        inner: R,
        bytes: Rc<Cell<usize>>,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let before = buffer.filled().len();
            let result = Pin::new(&mut self.inner).poll_read(cx, buffer);
            self.bytes
                .set(self.bytes.get() + buffer.filled().len() - before);
            result
        }
    }

    /// Wraps `contents` in a line reader whose read buffer holds `read_buffer` bytes, and returns
    /// it with a count of the bytes it has read.
    fn line_reader(
        contents: &str,
        read_buffer: usize,
        max_line_bytes: usize,
    ) -> (
        LineReader<BufReader<CountingReader<&[u8]>>>,
        Rc<Cell<usize>>,
    ) {
        let bytes = Rc::new(Cell::new(0));
        let inner = CountingReader {
            inner: contents.as_bytes(),
            bytes: Rc::clone(&bytes),
        };
        let reader = BufReader::with_capacity(read_buffer, inner);
        let reader = LineReader::new(PathBuf::from("logs.json"), reader, max_line_bytes);
        (reader, bytes)
    }

    /// Calls `read_line` until the end of the file and returns, in order, the batches read and the
    /// lines reported as bad. Checks that no call reads more than `read_buffer` bytes, and that the
    /// line buffer stops growing once the first batch has been read.
    async fn read_all(
        reader: &mut LineReader<BufReader<CountingReader<&[u8]>>>,
        bytes: &Cell<usize>,
        read_buffer: usize,
    ) -> Vec<&'static str> {
        let mut buffer = Vec::new();
        let mut capacity = None;
        let mut events = Vec::new();
        loop {
            let (bytes_before, bad_before) = (bytes.get(), reader.bad_lines);
            let line = reader
                .read_line(SignalType::Logs, &mut buffer)
                .await
                .expect("reads line");
            assert!(
                bytes.get() - bytes_before <= read_buffer,
                "read past one buffer"
            );
            if reader.bad_lines > bad_before {
                events.push("bad");
            }
            match line {
                Line::Batch(_) => {
                    events.push("batch");
                    let _ = capacity.get_or_insert(buffer.capacity());
                }
                Line::Skipped => {}
                Line::EndOfFile => return events,
            }
            if let Some(capacity) = capacity {
                assert_eq!(capacity, buffer.capacity(), "line buffer grew");
            }
        }
    }

    /// Scenario: Batches are taken one by one from a file whose lines are longer than the read
    /// buffer.
    /// Guarantees: Every line becomes a batch, each call reads at most one read buffer, so control
    /// messages can be handled in between, and the line buffer does not grow after the first line.
    #[tokio::test]
    async fn reads_files_one_buffer_at_a_time() {
        const READ_BUFFER: usize = 64;
        const LINES: usize = 100;
        let line = logs_line("a", 1);
        assert!(line.len() > READ_BUFFER);
        let mut contents = String::new();
        for _ in 0..LINES {
            writeln!(contents, "{line}").expect("writes to string");
        }

        let (mut reader, bytes) = line_reader(&contents, READ_BUFFER, usize::MAX);
        let events = read_all(&mut reader, &bytes, READ_BUFFER).await;
        assert_eq!(events, ["batch"; LINES]);
    }

    /// Scenario: Lines at the limit alternate with lines far over it, the last of which has no
    /// newline, and every line spans several reads.
    /// Guarantees: Lines at the limit are replayed, and longer lines are skipped and reported
    /// one read buffer at a time, without the line buffer growing to hold them.
    #[tokio::test]
    async fn skips_lines_longer_than_max_line_bytes() {
        const READ_BUFFER: usize = 16;
        let fits = logs_line("a", 1);
        let max = fits.len();
        // Whitespace keeps the long line valid JSON, so only its length can reject it.
        let too_long = format!("{fits}{}", " ".repeat(10 * max));
        let contents = format!("{fits}\n{too_long}\n{fits}\n{too_long}");

        let (mut reader, bytes) = line_reader(&contents, READ_BUFFER, max);
        let events = read_all(&mut reader, &bytes, READ_BUFFER).await;
        assert_eq!(events, ["batch", "bad", "batch", "bad"]);
        let Some((2, BadLine::TooLong { length, max: limit })) = reader.first_bad_line else {
            panic!("expected line 2 to be too long");
        };
        assert_eq!((length, limit), (11 * max, max));
    }

    // File discovery

    fn create_files(root: &TempDir, names: &[&str]) {
        for name in names {
            let path = root.path().join(name);
            fs::create_dir_all(path.parent().expect("has a parent")).expect("creates directory");
            fs::write(path, "").expect("creates file");
        }
    }

    fn find_names(root: &TempDir, patterns: &[&str]) -> Vec<String> {
        let globs: Vec<_> = patterns
            .iter()
            .map(|pattern| format!("{}/{pattern}", root.path().display()))
            .collect();
        find_files(&globs)
            .expect("globs are valid")
            .iter()
            .map(|path| {
                let path = path.strip_prefix(root.path()).expect("is below the root");
                path.to_string_lossy().replace('\\', "/")
            })
            .collect()
    }

    /// Scenario: A rotated capture has files with and without a rotation reason, and the active
    /// file, whose name sorts before the rotated ones.
    /// Guarantees: Files are ordered by timestamp with the active file last.
    #[test]
    fn orders_rotated_files_before_the_active_file() {
        let root = TempDir::new().expect("creates directory");
        create_files(
            &root,
            &[
                "data.json",
                "data-2022-09-14T05-02-14.174.json",
                "data-2022-09-14T05-02-14.173-size.json",
                "data-2021-12-31T23-59-59.999-size.json",
            ],
        );
        assert_eq!(
            find_names(&root, &["data*.json"]),
            [
                "data-2021-12-31T23-59-59.999-size.json",
                "data-2022-09-14T05-02-14.173-size.json",
                "data-2022-09-14T05-02-14.174.json",
                "data.json",
            ]
        );
    }

    /// Scenario: `group_by` wrote nested directories, and the globs overlap and match a directory.
    /// Guarantees: Every file is found once, directories are skipped, timestamps order files
    /// across directories, and ties are broken by path.
    #[test]
    fn finds_nested_files_once() {
        let root = TempDir::new().expect("creates directory");
        create_files(
            &root,
            &[
                "b/cart.json",
                "a/deep/checkout.json",
                "a/deep/checkout-2022-01-02T00-00-00.000-size.json",
                "b/cart-2022-01-01T00-00-00.000-size.json",
                "b/cart.txt",
                "dir.json/ignored.txt",
            ],
        );
        assert_eq!(
            find_names(&root, &["**/*.json", "b/*.json"]),
            [
                "b/cart-2022-01-01T00-00-00.000-size.json",
                "a/deep/checkout-2022-01-02T00-00-00.000-size.json",
                "a/deep/checkout.json",
                "b/cart.json",
            ]
        );
    }

    /// Scenario: File names contain dates that are not rotation timestamps, several timestamps,
    /// or no extension.
    /// Guarantees: Only the last complete timestamp is used.
    #[test]
    fn recognizes_only_rotation_timestamps() {
        let timestamp = |name: &str| rotation_timestamp(Path::new(name));
        let expected = Some("2022-09-14T05-02-14.173".to_owned());

        assert_eq!(timestamp("data-2022-09-14T05-02-14.173-size"), expected);
        assert_eq!(
            timestamp("x-2020-01-01T00-00-00.000-2022-09-14T05-02-14.173-size.json"),
            expected
        );
        assert_eq!(timestamp("data.json"), None);
        assert_eq!(timestamp("data-2022-09-14.json"), None);
        assert_eq!(timestamp("data-2022-09-14T05:02:14.173.json"), None);
        assert_eq!(timestamp(""), None);
    }

    /// Scenario: A glob matches nothing and another is malformed.
    /// Guarantees: The first yields no files and the second is an error.
    #[test]
    fn reports_invalid_globs() {
        let root = TempDir::new().expect("creates directory");
        assert!(find_names(&root, &["*.json"]).is_empty());
        assert!(find_files(&["a/***".to_owned()]).is_err());
    }

    // Pacing

    fn pacer(rate: u64, smooth: bool, now: Instant) -> Pacer {
        Pacer::new(NonZeroU64::new(rate), smooth, now)
    }

    fn millis(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// Scenario: Batches that do not divide the rate evenly are scheduled back to back.
    /// Guarantees: A window takes batches until its budget is used up, and what the last one uses
    /// beyond that is missing from the next window.
    #[test]
    fn excess_is_taken_from_the_next_window() {
        let start = Instant::now();
        let mut pacer = pacer(100, false, start);
        assert_eq!(pacer.schedule(start, 60), start);
        assert_eq!(pacer.schedule(start, 40), start);
        // The first window is used up exactly, and the second one exceeded by 80.
        assert_eq!(pacer.schedule(start, 90), start + WINDOW);
        assert_eq!(pacer.schedule(start, 90), start + WINDOW);
        // That leaves a budget of 20 for the third window, which this batch uses up.
        assert_eq!(pacer.schedule(start + WINDOW, 20), start + WINDOW * 2);
        assert_eq!(pacer.schedule(start + WINDOW, 1), start + WINDOW * 3);
    }

    /// Scenario: A batch much larger than the rate arrives between small batches.
    /// Guarantees: It is sent whole and delays the next batch by one second and no more.
    #[test]
    fn oversized_batches_use_one_window_of_budget() {
        let start = Instant::now();
        let mut pacer = pacer(100, true, start);
        assert_eq!(pacer.schedule(start, 1), start);
        assert_eq!(pacer.schedule(start, 5_000), start + millis(10));
        assert_eq!(pacer.schedule(start, 1), start + WINDOW + millis(10));
        assert_eq!(pacer.schedule(start, 1), start + WINDOW + millis(20));
    }

    /// Scenario: The first batch ever scheduled is larger than the rate.
    /// Guarantees: It is sent immediately instead of waiting for a window that could never fit it.
    #[test]
    fn oversized_first_batch_is_sent_immediately() {
        let start = Instant::now();
        assert_eq!(pacer(100, true, start).schedule(start, 5_000), start);
    }

    /// Scenario: Batches of different sizes are scheduled in smooth mode.
    /// Guarantees: Each is due once the items before it have used their share of the window.
    #[test]
    fn smooth_mode_spaces_batches_by_item_count() {
        let start = Instant::now();
        let mut pacer = pacer(100, true, start);
        assert_eq!(pacer.schedule(start, 25), start);
        assert_eq!(pacer.schedule(start, 50), start + millis(250));
        assert_eq!(pacer.schedule(start, 25), start + millis(750));
        assert_eq!(pacer.schedule(start, 25), start + WINDOW);
    }

    /// Scenario: Equal batches that do not divide the rate evenly, or are larger than it, are
    /// replayed for many windows.
    /// Guarantees: The average rate is the configured one, or one batch per second if that is
    /// more, give or take a single batch overall.
    #[test]
    fn average_rate_matches_the_configured_rate() {
        const WINDOWS: u64 = 100;
        let start = Instant::now();
        let end = start + WINDOW * WINDOWS as u32;
        for (rate, batch, expected) in [
            (30, 8192, 8192),
            (8_000, 8192, 8192),
            (10_000, 8192, 10_000),
            (15_000, 8192, 15_000),
            (10_000, 600, 10_000),
        ] {
            for smooth in [true, false] {
                let mut pacer = pacer(rate, smooth, start);
                let mut sent = 0;
                let mut now = start;
                loop {
                    now = now.max(pacer.schedule(now, batch));
                    if now >= end {
                        break;
                    }
                    sent += batch;
                }
                assert!(
                    sent.abs_diff(expected * WINDOWS) <= batch,
                    "rate {rate}, batch {batch}, smooth {smooth}: sent {}/s",
                    sent / WINDOWS
                );
            }
        }
    }

    /// Scenario: No rate is configured.
    /// Guarantees: Every batch is due immediately, even in smooth mode.
    #[test]
    fn without_a_rate_batches_are_never_delayed() {
        let start = Instant::now();
        let mut pacer = Pacer::new(None, true, start);
        assert_eq!(pacer.schedule(start, 1_000_000), start);
        let later = start + millis(1);
        assert_eq!(pacer.schedule(later, 1_000_000), later);
    }

    /// Scenario: Sending stalls for several windows.
    /// Guarantees: A fresh window starts at the current time and the missed budget is not used.
    #[test]
    fn does_not_catch_up_after_a_stall() {
        let start = Instant::now();
        let mut pacer = pacer(100, false, start);
        assert_eq!(pacer.schedule(start, 100), start);
        let resumed = start + millis(5_500);
        assert_eq!(pacer.schedule(resumed, 100), resumed);
        assert_eq!(pacer.schedule(resumed, 100), resumed + WINDOW);
    }

    // Timestamps

    const NOW: u64 = 1_000_000;

    fn logs_at(records: &[(u64, u64)]) -> OtlpProtoMessage {
        // Each record gets its own resource, so that the epoch must span the whole message.
        let resource_logs = records
            .iter()
            .map(|&(time_unix_nano, observed_time_unix_nano)| ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        time_unix_nano,
                        observed_time_unix_nano,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect();
        OtlpProtoMessage::Logs(LogsData { resource_logs })
    }

    #[track_caller]
    fn assert_rebased(mut recorded: OtlpProtoMessage, expected: OtlpProtoMessage) {
        rebase_timestamps(&mut recorded, NOW);
        let bytes = |message: &OtlpProtoMessage| {
            let mut bytes = Vec::new();
            message.encode(&mut bytes).expect("encodes");
            bytes
        };
        assert_eq!(
            bytes(&recorded),
            bytes(&expected),
            "{recorded:?} != {expected:?}"
        );
    }

    /// Scenario: Log records before, after, and without a timestamp follow the first record.
    /// Guarantees: The first record moves to the current time, offsets in both directions are
    /// kept, and unset timestamps stay unset.
    #[test]
    fn logs_keep_their_offsets() {
        assert_rebased(
            logs_at(&[(500, 510), (700, 0), (450, 460), (0, 0)]),
            logs_at(&[
                (NOW, NOW + 10),
                (NOW + 200, 0),
                (NOW - 50, NOW - 40),
                (0, 0),
            ]),
        );
    }

    /// Scenario: The first record has no timestamps and the second only an observed time.
    /// Guarantees: The epoch is the first timestamp that is set.
    #[test]
    fn logs_epoch_falls_back_to_observed_time() {
        assert_rebased(
            logs_at(&[(0, 0), (0, 500), (600, 0)]),
            logs_at(&[(0, 0), (0, NOW), (NOW + 100, 0)]),
        );
    }

    /// Scenario: No record has a timestamp.
    /// Guarantees: The message is unchanged.
    #[test]
    fn logs_without_timestamps_are_unchanged() {
        assert_rebased(logs_at(&[(0, 0)]), logs_at(&[(0, 0)]));
    }

    /// Scenario: Recorded offsets are larger than the range available around the current time.
    /// Guarantees: Timestamps saturate instead of wrapping or panicking.
    #[test]
    fn extreme_offsets_saturate() {
        assert_rebased(logs_at(&[(u64::MAX, 1)]), logs_at(&[(NOW, 0)]));
        assert_rebased(logs_at(&[(1, u64::MAX)]), logs_at(&[(NOW, u64::MAX)]));
    }

    /// Scenario: A trace holds spans with start, end, and event times.
    /// Guarantees: All of them shift by the same amount, so durations are kept.
    #[test]
    fn traces_shift_every_timestamp() {
        let traces = |base: u64| {
            OtlpProtoMessage::Traces(TracesData {
                resource_spans: vec![ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans: vec![Span {
                            start_time_unix_nano: base,
                            end_time_unix_nano: base + 30,
                            events: vec![span::Event {
                                time_unix_nano: base + 10,
                                ..Default::default()
                            }],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            })
        };
        assert_rebased(traces(500), traces(NOW));
    }

    /// Scenario: One message holds every metric type, with start times and exemplars.
    /// Guarantees: The epoch is the first point's time rather than its start time, and every
    /// timestamp of every type shifts by the same amount.
    #[test]
    fn metrics_shift_every_timestamp() {
        let metrics = |base: u64| {
            let exemplars = || {
                vec![Exemplar {
                    time_unix_nano: base - 5,
                    ..Default::default()
                }]
            };
            let points = || {
                vec![NumberDataPoint {
                    start_time_unix_nano: base - 100,
                    time_unix_nano: base,
                    exemplars: exemplars(),
                    ..Default::default()
                }]
            };
            let data = [
                Data::Gauge(Gauge {
                    data_points: points(),
                }),
                Data::Sum(Sum {
                    data_points: points(),
                    ..Default::default()
                }),
                Data::Histogram(Histogram {
                    data_points: vec![HistogramDataPoint {
                        start_time_unix_nano: base - 100,
                        time_unix_nano: base + 1,
                        exemplars: exemplars(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                Data::ExponentialHistogram(ExponentialHistogram {
                    data_points: vec![ExponentialHistogramDataPoint {
                        start_time_unix_nano: base - 100,
                        time_unix_nano: base + 2,
                        exemplars: exemplars(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                Data::Summary(Summary {
                    data_points: vec![SummaryDataPoint {
                        start_time_unix_nano: base - 100,
                        time_unix_nano: base + 3,
                        ..Default::default()
                    }],
                }),
            ];
            OtlpProtoMessage::Metrics(MetricsData {
                resource_metrics: vec![ResourceMetrics {
                    scope_metrics: vec![ScopeMetrics {
                        metrics: data
                            .into_iter()
                            .map(|data| Metric {
                                data: Some(data),
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            })
        };
        assert_rebased(metrics(500), metrics(NOW));
    }
}
