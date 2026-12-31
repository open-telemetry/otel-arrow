# Syslog CEF Exporter

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `exporter:syslog_cef` (`urn:otel:exporter:syslog_cef`)
- Feature gate: `syslog-cef`
- Stability: Experimental

## Overview

The exporter forwards syslog and CEF log payloads over TCP, UDP, Unix domain
datagram sockets, or Unix domain stream sockets. It encodes incoming log payloads
into the `syslog-batch` representation using the syslog codec, extracts each
original syslog or CEF message, and adds transport framing (`newline` or
`octet_counting` for TCP and Unix stream sockets, or datagram framing for UDP
and Unix datagram sockets). The internal batch envelope is never sent. Non-log
signals receive a permanent NACK.

## Configuration

TCP with newline framing (the default):

```yaml
type: exporter:syslog_cef
config:
  protocol:
    tcp:
      endpoint: "syslog.example.com:514"
      framing: newline
  io_timeout: "5s"
  batch_timeout: "30s"
```

Set `framing: octet_counting` for RFC 6587 length-prefixed TCP messages. For
UDP, use:

```yaml
type: exporter:syslog_cef
config:
  protocol:
    udp:
      endpoint: "127.0.0.1:514"
  io_timeout: "5s"
  batch_timeout: "30s"
```

The destination `endpoint` is formatted as `host:port` and accepts numeric IP
addresses and DNS hostnames.

For local Unix syslog daemons (such as `/dev/log` on Linux), use `unix_datagram`
(Unix targets only):

```yaml
type: exporter:syslog_cef
config:
  protocol:
    unix_datagram:
      path: "/dev/log"
  io_timeout: "5s"
  batch_timeout: "30s"
```

For local daemons listening on a Unix domain stream socket (`SOCK_STREAM`), use
`unix_stream` (Unix targets only; `framing` defaults to `newline` and also
supports `octet_counting`):

```yaml
type: exporter:syslog_cef
config:
  protocol:
    unix_stream:
      path: "/var/run/syslog.sock"
      framing: newline
  io_timeout: "5s"
  batch_timeout: "30s"
```

Timeouts (`io_timeout` and `batch_timeout`) are optional human-readable durations
that default to 5 seconds and 30 seconds respectively. TLS is not part of this phase.

## Send semantics

The exporter sends messages sequentially with one pipeline-local connection
or connected datagram socket and no extra queue, so slow sends backpressure the
upstream channel. Network and socket operations time out after `io_timeout`, and an entire
batch after `batch_timeout`. TCP and Unix stream sockets connect on the first batch and reconnect after a failed write. UDP and
Unix datagram sockets send one message per datagram and reconnect after transport
errors; Unix datagram sends also retry transient buffer exhaustion (`ENOBUFS`)
on the current datagram with bounded backoff under active timeouts.

The exporter rejects empty messages. Newline framing (TCP and `unix_stream`)
rejects messages that contain LF or exceed the receiver's 16 KiB frame limit
including the delimiter. UDP rejects messages that reach the receiver's 16 KiB
receive buffer limit. Octet-counted TCP, octet-counted `unix_stream`, and Unix
datagrams accept messages up to 16 KiB, or the OS Unix datagram socket send
limit when smaller and known beforehand. These checks happen for the entire
batch before the first send.

Successful writes count as local transport acceptance, not receiver processing.
The exporter ACKs a batch only after all its messages are written. On a send
failure, it emits a retryable NACK (or a permanent `Refused` NACK if the OS
reports `EMSGSIZE`); messages written earlier in that batch may be duplicated if
an upstream retry resends it. TCP and Unix stream sockets have no per-message
delivery confirmation, and UDP may drop datagrams after a successful local send.

## Telemetry

The exporter emits the standard `exporter.attempted` boundary metrics for each
external message submission:

- `exporter.attempted.messages`: delivery attempts with an `outcome` attribute (`success`, `failure`, or `refused`) and, for failures and refusals, `error.type`.
- `exporter.attempted.duration`: duration of each export attempt, including backend latency.
- `exporter.attempted.payload.size`: application payload bytes submitted per attempt.
- `exporter.attempted.items`: number of signal items handled per attempt (1 item per submitted message).

Failed and refused attempts carry `error.type`: this exporter classifies its
node-specific errors into the shared
[error type taxonomy](../../../../../docs/telemetry/metrics-guide.md#error-types),
which also determines the `outcome`. Successful attempts never carry
`error.type`.
