// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

pub(crate) use super::super::partial_state::Partial;
use super::super::partial_state::{self, Framing};
use super::*;
use crate::receivers::filelog_receiver::{
    decoder::{Encoding, OnDecodeError},
    framer::{LineConfig, LineError, LineFramer, LineStart, PartialCompletion},
    multiline::{MultilineConfig, MultilineError, MultilineFramer, RecordStart},
    multiline_pattern::{BoundaryMatcher, BoundaryPattern},
    reassembly::{ReassemblerConfig, ReassemblyError},
};

#[derive(Clone, Debug)]
pub(crate) enum FramingConfig {
    Line(LineConfig),
    Multiline(MultilineConfig, BoundaryPattern),
    Reassembler(ReassemblerConfig),
}

impl FramingConfig {
    #[cfg(test)]
    pub(crate) fn reassembler(
        factory: Arc<dyn super::super::reassembly::FormatReassemblerFactory>,
    ) -> Result<Self, Fault> {
        ReassemblerConfig::new(factory)
            .map(Self::Reassembler)
            .map_err(|_| Fault::Configuration)
    }

    fn history_bytes(&self) -> Result<usize, Fault> {
        partial_state::history_bytes(self.lookahead_bytes()?).ok_or(Fault::Configuration)
    }

    fn lookahead_bytes(&self) -> Result<usize, Fault> {
        match self {
            Self::Line(_) => Ok(0),
            // UTF-16 source uses at most two raw bytes per decoded line byte.
            Self::Multiline(c, _) => c
                .line
                .max_line_bytes
                .checked_mul(2)
                .ok_or(Fault::Configuration),
            Self::Reassembler(c) => Ok(c.lookahead_bytes),
        }
    }

    pub(crate) fn slot_bytes(&self, read_bytes: usize) -> Result<usize, Fault> {
        let payload = match self {
            Self::Line(c) => c.payload_peak_bytes().map_err(|_| Fault::Configuration)?,
            Self::Multiline(c, _) => c.payload_peak_bytes().map_err(|_| Fault::Configuration)?,
            Self::Reassembler(c) => c.payload_peak_bytes,
        };
        partial_state::slot_bytes(payload, read_bytes, self.lookahead_bytes()?)
            .ok_or(Fault::Configuration)
    }

    pub(crate) fn create(
        &self,
        offset: u64,
        initial: bool,
        window: &Window,
        resume: cp::FramingResume,
    ) -> Result<Partial, Fault> {
        let framer = match self {
            Self::Line(c) => Framing::Line(
                LineFramer::new(
                    *c,
                    match resume {
                        cp::FramingResume::Clean if initial => LineStart::NewStream,
                        cp::FramingResume::Clean => LineStart::ResumeAt(offset),
                        cp::FramingResume::Continuation {
                            record_start_offset,
                            record_end_offset: 0,
                            next_fragment_index,
                        } => LineStart::Continuation {
                            offset,
                            continuation: super::super::framer::LineContinuation {
                                record_start_offset,
                                next_fragment_index,
                            },
                        },
                        _ => return Err(Fault::Configuration),
                    },
                )
                .map_err(|_| Fault::Configuration)?,
            ),
            Self::Multiline(c, pattern) => Framing::Multiline(
                MultilineFramer::new(*c, pattern.clone(), record_start(offset, initial, resume))
                    .map_err(|_| Fault::Configuration)?,
            ),
            Self::Reassembler(c) => Framing::Reassembler(
                c.factory
                    .create(record_start(offset, initial, resume))
                    .map_err(|_| Fault::Configuration)?,
            ),
        };
        let history_limit = self.history_bytes()?;
        let mut history = VecDeque::new();
        history.extend(window.bytes());
        Ok(Partial {
            framer,
            input: Vec::new(),
            cursor: 0,
            history,
            history_end: offset,
            history_limit,
            continuing: resume != cp::FramingResume::Clean,
        })
    }

    pub(crate) fn matcher(&self) -> Option<BoundaryMatcher> {
        match self {
            Self::Line(_) | Self::Reassembler(_) => None,
            Self::Multiline(_, p) => Some(p.matcher()),
        }
    }

    pub(crate) fn fails_on_decode_error(&self) -> bool {
        match self {
            Self::Line(c) => {
                c.encoding != Encoding::Raw && c.on_decode_error == OnDecodeError::Fail
            }
            Self::Multiline(c, _) => {
                c.line.encoding != Encoding::Raw && c.line.on_decode_error == OnDecodeError::Fail
            }
            Self::Reassembler(c) => c.can_fail_on_idle_completion,
        }
    }
}

fn record_start(offset: u64, initial: bool, resume: cp::FramingResume) -> RecordStart {
    match resume {
        cp::FramingResume::Clean if initial => RecordStart::NewStream,
        cp::FramingResume::Clean => RecordStart::ResumeAt(offset),
        cp::FramingResume::Continuation {
            record_start_offset,
            record_end_offset,
            next_fragment_index,
        } => RecordStart::Continuation {
            offset,
            continuation: super::super::multiline::RecordContinuation {
                record_start_offset,
                record_end_offset,
                next_fragment_index,
            },
        },
    }
}

pub(crate) use super::super::batch::Frame;

#[derive(Debug)]
pub(crate) enum FramingFailure {
    Line(LineError),
    Multiline(MultilineError),
    Reassembler(ReassemblyError),
}

pub(crate) struct Step {
    pub consumed: usize,
    pub advanced: bool,
    pub frame: Option<Frame>,
    pub error: Option<FramingFailure>,
}

pub(crate) struct Completion {
    pub frame: Option<Frame>,
    pub complete: bool,
    pub error: Option<FramingFailure>,
}

impl Partial {
    pub(crate) fn next(
        &mut self,
        input: &[u8],
        matcher: &mut Option<BoundaryMatcher>,
    ) -> Result<Step, Fault> {
        let step = match &mut self.framer {
            Framing::Line(f) => match f.scheduler_step(input) {
                Ok(s) => Step {
                    consumed: s.consumed,
                    advanced: s.advanced,
                    frame: s.frame.map(Frame::Line),
                    error: None,
                },
                Err(e) => Step {
                    consumed: e.consumed,
                    advanced: false,
                    frame: None,
                    error: Some(FramingFailure::Line(e.error)),
                },
            },
            Framing::Multiline(f) => {
                match f.scheduler_step(input, matcher.as_mut().expect("multiline matcher")) {
                    Ok(s) => Step {
                        consumed: s.consumed,
                        advanced: s.advanced,
                        frame: s.frame.map(Frame::Multiline),
                        error: None,
                    },
                    Err(e) => Step {
                        consumed: e.consumed,
                        advanced: false,
                        frame: None,
                        error: Some(FramingFailure::Multiline(e.error)),
                    },
                }
            }
            Framing::Reassembler(f) => {
                // Pass `self.history_end` so the reassembler validates source-offset
                // continuity against the scheduler's own byte accounting.
                match f.next(self.history_end, input) {
                    Ok(s) => Step {
                        consumed: s.consumed,
                        advanced: s.advanced,
                        frame: s.frame.map(Frame::Multiline),
                        error: None,
                    },
                    Err(e) => Step {
                        consumed: e.consumed,
                        advanced: false,
                        frame: None,
                        error: Some(FramingFailure::Reassembler(e.error)),
                    },
                }
            }
        };
        // Reject out-of-bounds consumption or offset overflow before mutating
        // partial state so pluggable reassemblers cannot panic slice indexing
        // or desynchronize `history_end`.
        if step.consumed > input.len() {
            return Err(Fault::SourceContract);
        }
        // Returning `advanced == false` tells the scheduler to stop draining and
        // read fresh bytes, overwriting any unconsumed buffer slice.
        if step.error.is_none()
            && !step.advanced
            && (!input.is_empty() || step.consumed != 0 || step.frame.is_some())
        {
            return Err(Fault::SourceContract);
        }
        let next_history_end = self
            .history_end
            .checked_add(step.consumed as u64)
            .ok_or(Fault::SourceContract)?;
        if let Some(frame) = &step.frame {
            self.continuing = !frame.complete_record();
        }
        if step.consumed != 0 {
            // A bulk UTF-8 prefix may exceed the entire history window.
            if self.history.capacity() < self.history_limit {
                self.history
                    .reserve_exact(self.history_limit - self.history.len());
            }
            let tail = &input[step.consumed.saturating_sub(self.history_limit)..step.consumed];
            let excess = (self.history.len() + tail.len()).saturating_sub(self.history_limit);
            drop(self.history.drain(..excess));
            self.history.extend(tail);
        }
        self.history_end = next_history_end;
        Ok(step)
    }

    pub(crate) fn complete_partial(
        &mut self,
        reason: PartialCompletion,
        matcher: &mut Option<BoundaryMatcher>,
    ) -> Completion {
        let step = match &mut self.framer {
            Framing::Line(f) => match f.complete_partial(reason) {
                Ok(s) => Completion {
                    frame: s.frame.map(Frame::Line),
                    complete: s.complete,
                    error: None,
                },
                Err(e) => Completion {
                    frame: None,
                    complete: true,
                    error: Some(FramingFailure::Line(e.error)),
                },
            },
            Framing::Multiline(f) => {
                match f.complete_partial(reason, matcher.as_mut().expect("multiline matcher")) {
                    Ok(s) => Completion {
                        frame: s.frame.map(Frame::Multiline),
                        complete: s.complete,
                        error: None,
                    },
                    Err(e) => Completion {
                        frame: None,
                        complete: true,
                        error: Some(FramingFailure::Multiline(e.error)),
                    },
                }
            }
            Framing::Reassembler(f) => match f.complete_partial(reason) {
                Ok(s) => Completion {
                    frame: s.frame.map(Frame::Multiline),
                    complete: s.complete,
                    error: None,
                },
                Err(error) => Completion {
                    frame: None,
                    complete: true,
                    error: Some(FramingFailure::Reassembler(error)),
                },
            },
        };
        if let Some(frame) = &step.frame {
            self.continuing = !frame.complete_record();
        }
        step
    }

    pub(crate) fn boundary(&self, offset: u64) -> Result<Window, Fault> {
        let behind = usize::try_from(
            self.history_end
                .checked_sub(offset)
                .ok_or(Fault::Accounting)?,
        )
        .map_err(|_| Fault::Accounting)?;
        let len = offset.min(64) as usize;
        let end = self
            .history
            .len()
            .checked_sub(behind)
            .ok_or(Fault::Accounting)?;
        let start = end.checked_sub(len).ok_or(Fault::Accounting)?;
        let mut result = Window {
            end: offset,
            data: [0; 64],
        };
        for (out, byte) in result.data[..len]
            .iter_mut()
            .zip(self.history.range(start..end))
        {
            *out = *byte;
        }
        Ok(result)
    }

    pub(crate) fn has_pending_bytes(&self) -> bool {
        self.cursor < self.input.len()
            || match &self.framer {
                Framing::Line(f) => f.pending_source_start().is_some(),
                Framing::Multiline(f) => f.pending_source_start().is_some(),
                Framing::Reassembler(f) => f.pending_source_start().is_some(),
            }
    }

    pub(crate) fn unfinished(&self) -> bool {
        self.continuing || self.has_pending_bytes()
    }

    pub(crate) fn used(&self) -> usize {
        size_of::<Self>()
            + self.input.capacity()
            + self.history.capacity()
            + match &self.framer {
                Framing::Line(f) => f.retained_capacity(),
                Framing::Multiline(f) => f.retained_capacity(),
                Framing::Reassembler(f) => f.retained_capacity(),
            }
    }
}
