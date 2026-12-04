# Shared syslog and CEF event registry

An offline Weaver registry of structured events, independent of wire format:

```text
events.yaml -> trafficgen -> structured logs -> output codec -> syslog / CEF
```

| ID | Data shape |
| --- | --- |
| `syslog.common` | Shared syslog and required CEF headers |
| `syslog.application` | Application messages |
| `syslog.firewall` | Network addresses, ports, and actions |
| `syslog.vendor_firewall` | Rich firewall, threat, NAT, file, request, and vendor extensions |
| `syslog.generic` | Short status lines through verbose key-value audit messages |

From `rust/otap-dataflow`, set
`registry_path: ./crates/pdata-codec/src/codecs/syslog/registry`.
Trafficgen cycles the four events per batch; use at least four logs to include
each. Message examples use parser-style attributes: `syslog.content` (RFC 3164),
`syslog.message` (RFC 5424), and `msg` (CEF). Custom CEF fields use
the bare wire names, such as `cs1` and `vendorZone`, exactly as the receiver does.
The encoder escapes their values without renaming their keys.

## Workload diversity

| Dimension | Examples |
| --- | --- |
| Headers | Eight hosts, applications, process IDs, and message IDs; ten facilities and all eight syslog severities |
| Network fields | Eight source/destination addresses and ports, multiple protocols, users, actions, and device IDs |
| Rich CEF | Session counters, NAT, interfaces, domains, file hashes/paths, HTTP requests, and vendor fields |
| Generic payloads | Short status lines, medium request records, and audit messages over 1 KiB |
| Escaping | Pipes, backslashes, equals signs, quoted text, paths, and empty CEF extension values |

Trafficgen independently samples each attribute's examples for every fresh log.
For example, two `syslog.vendor_firewall` records can share an event shape while
using different addresses, ports, users, session IDs, and file hashes. CEF emits
these as extensions; plain syslog emits the selected message text and headers.
The generic event puts its key-value context in the message itself, so plain
syslog also exercises longer payloads.

## Encoding

Set `codecs.bindings.syslog-batch.options.profile` to `rfc3164`, `rfc5424`
(default), `cef`, `cef_rfc3164`, or `cef_rfc5424`. Test-oriented `all` rotates
through that order per record, continuing across successful batches. An explicit
profile forces re-encoding instead of forwarding existing syslog bytes.

A nonempty string body overrides the message attributes above. CEF requires its
six `cef.*` header attributes. Unmapped generated fields are omitted.
Receiver-originated CEF retains its bare extension names and semantic header
values, including when wrapped by a plain syslog profile. RFC 5424 preserves
structured data; conversions that cannot represent it fail explicitly.
See [encoding behavior](../syslog-encoding-behavior.md) for message precedence,
header defaults, validation, escaping, timestamps, and limits.

The [console sample](../../../../../../configs/trafficgen-syslog-semconv-console.yaml)
uses `all` to rotate the five formats per record across batches. Its syslog
exporter sends the messages over TCP to a second pipeline's syslog receiver,
which decodes and displays them on the console.
Registry files require a local path and are not embedded in the binary.

## Encoder benchmark

`cargo bench -p benchmarks --bench codec_encoders` uses this registry through
trafficgen's Weaver loader and log generator. Registry resolution and generation
run once before timing; fixed timestamps and deterministic example selection
give every codec the same inputs. Changing the registry changes the benchmark
workload, so earlier fixture results are not directly comparable.
