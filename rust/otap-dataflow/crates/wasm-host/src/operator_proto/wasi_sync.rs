// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Minimal pure-synchronous WASI P2 bindings for RFC #5243 prototype operators.
//!
//! `wasmtime_wasi::p2::add_to_linker_sync` routes blocking stream and poll
//! methods through `wasmtime_wasi::runtime::in_tokio`, which calls
//! `Handle::try_current().block_on(...)` and panics when invoked inside OTAP's
//! Tokio `LocalRuntime` (for example when a Rust guest panics and writes to
//! `stderr`). It also links `wasi:clocks/monotonic-clock::subscribe-duration`
//! and `wasi:io/poll::block`, letting a guest sleep past Epoch and Fuel guards.
//!
//! Linking only the narrow CLI, monotonic-clock, and I/O interfaces required by
//! `wasm32-wasip2` guests with pure-synchronous stubs keeps execution inside
//! Tokio safe, rejects blocking waits and polls immediately, and omits
//! filesystem, sockets, random, and wall-clock capabilities.

use std::time::Instant;

use wasmtime::component::{HasSelf, Linker, Resource, ResourceTable};
use wasmtime_wasi::p2::bindings::cli::{
    environment, exit, stderr, stdin, stdout, terminal_input, terminal_output, terminal_stderr,
    terminal_stdin, terminal_stdout,
};
use wasmtime_wasi::p2::bindings::clocks::monotonic_clock;
use wasmtime_wasi::p2::bindings::sync::io::{error, poll, streams};
use wasmtime_wasi::p2::pipe::{ClosedInputStream, SinkOutputStream};
use wasmtime_wasi::p2::{DynInputStream, DynOutputStream, DynPollable, StreamError, StreamResult};

use super::OperatorHostState;

const SINK_WRITE_BUDGET: u64 = 4096;
const CLOCK_WAIT_UNSUPPORTED: &str =
    "WASI monotonic clock waits are not supported in synchronous operators";
const POLL_UNSUPPORTED: &str = "WASI poll is not supported in synchronous operators";
const STREAM_POLL_UNSUPPORTED: &str =
    "WASI stream polling is not supported in synchronous operators";

/// Link only the non-blocking CLI, clock, and I/O WASI P2 interfaces needed by
/// `wasm32-wasip2` Rust components without entering Tokio or exposing blocking
/// timers, filesystem, sockets, or random sources.
pub(super) fn add_sync_wasi_p2_stubs(
    linker: &mut Linker<OperatorHostState>,
) -> wasmtime::Result<()> {
    type S = OperatorHostState;
    type H = HasSelf<OperatorHostState>;

    environment::add_to_linker::<S, H>(linker, |s| s)?;
    exit::add_to_linker::<S, H>(linker, |s| s)?;
    stdin::add_to_linker::<S, H>(linker, |s| s)?;
    stdout::add_to_linker::<S, H>(linker, |s| s)?;
    stderr::add_to_linker::<S, H>(linker, |s| s)?;
    terminal_input::add_to_linker::<S, H>(linker, |s| s)?;
    terminal_output::add_to_linker::<S, H>(linker, |s| s)?;
    terminal_stdin::add_to_linker::<S, H>(linker, |s| s)?;
    terminal_stdout::add_to_linker::<S, H>(linker, |s| s)?;
    terminal_stderr::add_to_linker::<S, H>(linker, |s| s)?;
    monotonic_clock::add_to_linker::<S, H>(linker, |s| s)?;
    error::add_to_linker::<S, H>(linker, |s| s)?;
    poll::add_to_linker::<S, H>(linker, |s| s)?;
    streams::add_to_linker::<S, H>(linker, |s| s)?;
    Ok(())
}

impl environment::Host for OperatorHostState {
    fn get_environment(&mut self) -> wasmtime::Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    fn get_arguments(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn initial_cwd(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(None)
    }
}

impl exit::Host for OperatorHostState {
    fn exit(&mut self, status: Result<(), ()>) -> wasmtime::Result<()> {
        let code = if status.is_ok() { 0 } else { 1 };
        Err(wasmtime::Error::msg(format!(
            "guest called wasi:cli/exit with status {code}"
        )))
    }

    fn exit_with_code(&mut self, status_code: u8) -> wasmtime::Result<()> {
        Err(wasmtime::Error::msg(format!(
            "guest called wasi:cli/exit with status {status_code}"
        )))
    }
}

impl stdin::Host for OperatorHostState {
    fn get_stdin(&mut self) -> wasmtime::Result<Resource<DynInputStream>> {
        Ok(self
            .table
            .push(Box::new(ClosedInputStream) as DynInputStream)?)
    }
}

impl stdout::Host for OperatorHostState {
    fn get_stdout(&mut self) -> wasmtime::Result<Resource<DynOutputStream>> {
        Ok(self
            .table
            .push(Box::new(SinkOutputStream) as DynOutputStream)?)
    }
}

impl stderr::Host for OperatorHostState {
    fn get_stderr(&mut self) -> wasmtime::Result<Resource<DynOutputStream>> {
        Ok(self
            .table
            .push(Box::new(SinkOutputStream) as DynOutputStream)?)
    }
}

impl terminal_input::Host for OperatorHostState {}

impl terminal_input::HostTerminalInput for OperatorHostState {
    fn drop(&mut self, rep: Resource<terminal_input::TerminalInput>) -> wasmtime::Result<()> {
        let _ = self.table.delete(rep)?;
        Ok(())
    }
}

impl terminal_output::Host for OperatorHostState {}

impl terminal_output::HostTerminalOutput for OperatorHostState {
    fn drop(&mut self, rep: Resource<terminal_output::TerminalOutput>) -> wasmtime::Result<()> {
        let _ = self.table.delete(rep)?;
        Ok(())
    }
}

impl terminal_stdin::Host for OperatorHostState {
    fn get_terminal_stdin(
        &mut self,
    ) -> wasmtime::Result<Option<Resource<terminal_input::TerminalInput>>> {
        Ok(None)
    }
}

impl terminal_stdout::Host for OperatorHostState {
    fn get_terminal_stdout(
        &mut self,
    ) -> wasmtime::Result<Option<Resource<terminal_output::TerminalOutput>>> {
        Ok(None)
    }
}

impl terminal_stderr::Host for OperatorHostState {
    fn get_terminal_stderr(
        &mut self,
    ) -> wasmtime::Result<Option<Resource<terminal_output::TerminalOutput>>> {
        Ok(None)
    }
}

impl monotonic_clock::Host for OperatorHostState {
    fn now(&mut self) -> wasmtime::Result<monotonic_clock::Instant> {
        Instant::now()
            .saturating_duration_since(self.monotonic_origin)
            .as_nanos()
            .try_into()
            .map_err(wasmtime::Error::from)
    }

    fn resolution(&mut self) -> wasmtime::Result<monotonic_clock::Duration> {
        Ok(1)
    }

    fn subscribe_instant(
        &mut self,
        _when: monotonic_clock::Instant,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        Err(wasmtime::Error::msg(CLOCK_WAIT_UNSUPPORTED))
    }

    fn subscribe_duration(
        &mut self,
        _when: monotonic_clock::Duration,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        Err(wasmtime::Error::msg(CLOCK_WAIT_UNSUPPORTED))
    }
}

impl error::Host for OperatorHostState {}

impl error::HostError for OperatorHostState {
    fn to_debug_string(&mut self, err: Resource<error::Error>) -> wasmtime::Result<String> {
        Ok(format!("{:?}", self.table.get(&err)?))
    }

    fn drop(&mut self, err: Resource<error::Error>) -> wasmtime::Result<()> {
        let _ = self.table.delete(err)?;
        Ok(())
    }
}

impl poll::Host for OperatorHostState {
    fn poll(&mut self, _in_: Vec<Resource<DynPollable>>) -> wasmtime::Result<Vec<u32>> {
        Err(wasmtime::Error::msg(POLL_UNSUPPORTED))
    }
}

impl poll::HostPollable for OperatorHostState {
    fn ready(&mut self, _self_: Resource<DynPollable>) -> wasmtime::Result<bool> {
        Err(wasmtime::Error::msg(POLL_UNSUPPORTED))
    }

    fn block(&mut self, _self_: Resource<DynPollable>) -> wasmtime::Result<()> {
        Err(wasmtime::Error::msg(POLL_UNSUPPORTED))
    }

    fn drop(&mut self, rep: Resource<DynPollable>) -> wasmtime::Result<()> {
        let _ = self.table.delete(rep)?;
        Ok(())
    }
}

fn verify_stream<T: Send + 'static>(
    table: &ResourceTable,
    stream: &Resource<T>,
) -> Result<(), StreamError> {
    let _ = table.get(stream).map_err(|e| StreamError::Trap(e.into()))?;
    Ok(())
}

impl streams::Host for OperatorHostState {
    fn convert_stream_error(&mut self, err: StreamError) -> wasmtime::Result<streams::StreamError> {
        match err {
            StreamError::Closed => Ok(streams::StreamError::Closed),
            StreamError::LastOperationFailed(e) => Ok(streams::StreamError::LastOperationFailed(
                self.table.push(e)?,
            )),
            StreamError::Trap(e) => Err(e),
        }
    }
}

impl streams::HostOutputStream for OperatorHostState {
    fn drop(&mut self, stream: Resource<streams::OutputStream>) -> wasmtime::Result<()> {
        let _ = self.table.delete(stream)?;
        Ok(())
    }

    fn check_write(&mut self, stream: Resource<streams::OutputStream>) -> StreamResult<u64> {
        verify_stream(&self.table, &stream)?;
        Ok(SINK_WRITE_BUDGET)
    }

    fn write(
        &mut self,
        stream: Resource<streams::OutputStream>,
        _contents: Vec<u8>,
    ) -> StreamResult<()> {
        verify_stream(&self.table, &stream)
    }

    fn blocking_write_and_flush(
        &mut self,
        stream: Resource<streams::OutputStream>,
        _contents: Vec<u8>,
    ) -> StreamResult<()> {
        verify_stream(&self.table, &stream)
    }

    fn blocking_write_zeroes_and_flush(
        &mut self,
        stream: Resource<streams::OutputStream>,
        _len: u64,
    ) -> StreamResult<()> {
        verify_stream(&self.table, &stream)
    }

    fn subscribe(
        &mut self,
        _stream: Resource<streams::OutputStream>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        Err(wasmtime::Error::msg(STREAM_POLL_UNSUPPORTED))
    }

    fn write_zeroes(
        &mut self,
        stream: Resource<streams::OutputStream>,
        _len: u64,
    ) -> StreamResult<()> {
        verify_stream(&self.table, &stream)
    }

    fn flush(&mut self, stream: Resource<streams::OutputStream>) -> StreamResult<()> {
        verify_stream(&self.table, &stream)
    }

    fn blocking_flush(&mut self, stream: Resource<streams::OutputStream>) -> StreamResult<()> {
        verify_stream(&self.table, &stream)
    }

    fn splice(
        &mut self,
        dst: Resource<streams::OutputStream>,
        src: Resource<streams::InputStream>,
        _len: u64,
    ) -> StreamResult<u64> {
        verify_stream(&self.table, &dst)?;
        verify_stream(&self.table, &src)?;
        Err(StreamError::Closed)
    }

    fn blocking_splice(
        &mut self,
        dst: Resource<streams::OutputStream>,
        src: Resource<streams::InputStream>,
        _len: u64,
    ) -> StreamResult<u64> {
        verify_stream(&self.table, &dst)?;
        verify_stream(&self.table, &src)?;
        Err(StreamError::Closed)
    }
}

impl streams::HostInputStream for OperatorHostState {
    fn drop(&mut self, stream: Resource<streams::InputStream>) -> wasmtime::Result<()> {
        let _ = self.table.delete(stream)?;
        Ok(())
    }

    fn read(&mut self, stream: Resource<streams::InputStream>, _len: u64) -> StreamResult<Vec<u8>> {
        verify_stream(&self.table, &stream)?;
        Err(StreamError::Closed)
    }

    fn blocking_read(
        &mut self,
        stream: Resource<streams::InputStream>,
        _len: u64,
    ) -> StreamResult<Vec<u8>> {
        verify_stream(&self.table, &stream)?;
        Err(StreamError::Closed)
    }

    fn skip(&mut self, stream: Resource<streams::InputStream>, _len: u64) -> StreamResult<u64> {
        verify_stream(&self.table, &stream)?;
        Err(StreamError::Closed)
    }

    fn blocking_skip(
        &mut self,
        stream: Resource<streams::InputStream>,
        _len: u64,
    ) -> StreamResult<u64> {
        verify_stream(&self.table, &stream)?;
        Err(StreamError::Closed)
    }

    fn subscribe(
        &mut self,
        _stream: Resource<streams::InputStream>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        Err(wasmtime::Error::msg(STREAM_POLL_UNSUPPORTED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::{Config, Engine};

    /// Scenario: A guest writes to `wasi:cli/stderr` and flushes/drops the
    /// stream while running inside a Tokio `LocalRuntime` (`current_thread`).
    /// Guarantees: The pure-sync WASI P2 stubs complete without entering Tokio
    /// (`Handle::block_on`) or panicking the host runtime.
    #[test]
    fn sync_stderr_write_inside_tokio_local_runtime_does_not_panic() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build_local(Default::default())
            .expect("local runtime");
        rt.block_on(async {
            let mut state = OperatorHostState::new(64 * 1024);
            let err_stream = stderr::Host::get_stderr(&mut state).expect("stderr handle");
            let borrowed = Resource::new_borrow(err_stream.rep());
            streams::HostOutputStream::blocking_write_and_flush(
                &mut state,
                borrowed,
                b"guest panic message\n".to_vec(),
            )
            .expect("sink write succeeds synchronously");
            let borrowed = Resource::new_borrow(err_stream.rep());
            streams::HostOutputStream::blocking_flush(&mut state, borrowed)
                .expect("sink flush succeeds synchronously");
            streams::HostOutputStream::drop(&mut state, err_stream)
                .expect("drop succeeds synchronously");
        });
    }

    /// Scenario: A guest invokes `wasi:clocks/monotonic-clock::subscribe-duration`
    /// or `wasi:io/poll::poll`, or imports a forbidden `wasi:filesystem` interface.
    /// Guarantees: Blocking clock waits and polls trap immediately, and unlinked
    /// WASI capabilities fail instantiation.
    #[test]
    fn sync_wasi_stubs_reject_clock_waits_polls_and_filesystem_imports() {
        let mut state = OperatorHostState::new(64 * 1024);
        assert!(monotonic_clock::Host::subscribe_duration(&mut state, u64::MAX).is_err());
        assert!(monotonic_clock::Host::subscribe_instant(&mut state, 1).is_err());
        assert!(poll::Host::poll(&mut state, Vec::new()).is_err());

        let mut cfg = Config::new();
        let _ = cfg.wasm_component_model(true);
        let engine = Engine::new(&cfg).expect("engine");
        let mut linker = Linker::<OperatorHostState>::new(&engine);
        add_sync_wasi_p2_stubs(&mut linker).expect("link stubs");

        let fs_wat = r#"
            (component
                (import "wasi:filesystem/preopens@0.2.12"
                    (instance (export "get-directories" (func))))
            )
        "#;
        let comp = wasmtime::component::Component::new(
            &engine,
            wat::parse_str(fs_wat).expect("parse wat"),
        )
        .expect("compile component");
        let mut store = wasmtime::Store::new(&engine, OperatorHostState::new(64 * 1024));
        assert!(
            linker.instantiate(&mut store, &comp).is_err(),
            "filesystem import must not be linked"
        );
    }
}
