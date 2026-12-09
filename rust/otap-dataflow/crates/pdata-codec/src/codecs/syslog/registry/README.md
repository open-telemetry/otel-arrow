# Shared syslog and CEF event registry

An offline Weaver registry of structured events, independent of wire format:

```text
events.yaml -> trafficgen -> structured logs -> output codec -> syslog / CEF
```

| ID | Data shape |
| --- | --- |
| `syslog.common` | Shared syslog and required CEF headers |
| `syslog.application` | Application messages and key-value text |
| `syslog.firewall` | Network addresses, ports, and actions |
| `syslog.vendor_firewall` | Rich firewall, threat, NAT, file, request, and vendor extensions |

From `rust/otap-dataflow`, set
`registry_path: ./crates/pdata-codec/src/codecs/syslog/registry`.
Trafficgen cycles the three events per batch; use at least three logs to include
each. Message examples use parser-style attributes: `syslog.content` (RFC 3164),
`syslog.message` (RFC 5424), and `msg` (CEF). Custom CEF fields use
the bare wire names, such as `cs1` and `vendorZone`, exactly as the receiver does.
The encoder escapes their values without renaming their keys.

## Workload diversity

| Dimension | Examples |
| --- | --- |
| Headers | Hosts, applications, IDs, facilities, and severities |
| Network fields | Addresses, ports, protocols, users, actions, and device IDs |
| Rich CEF | Sessions, NAT, interfaces, files, HTTP requests, and vendor fields |
| Message text | Short status lines, request records, and long RFC 5424 audit text |
| Escaping | Pipes, backslashes, equals signs, quotes, and empty CEF values |

Live trafficgen independently samples each attribute's examples. Key-value
message text remains unparsed; CEF fields are emitted as extensions.

The 1,226-byte audit text is plain RFC 5424-only. RFC 3164 examples, including
wrapped CEF, fit the [1,024-byte limit](https://www.rfc-editor.org/rfc/rfc3164#section-4.1)
with headers and escaping.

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

`cargo bench -p benchmarks --bench codec_encoders` builds fixtures before timing,
using fixed timestamps and one deterministic example per event. It does not
measure the live trafficgen size mix. Registry changes alter benchmark inputs,
so earlier results are not directly comparable.
